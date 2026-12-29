//! COM refcount-verified `IMFSample` input pool for zero-allocation Media Foundation encoding.
//!
//! Eliminates 186–558 MB/s of per-frame `MFCreateMemoryBuffer` heap allocations and Windows
//! virtual-memory zero-fill page faults when streaming/recording 1080p60 NV12 through NVENC/AMF/QSV.
//!
//! Safety invariant: a pooled `IMFSample` and its attached `IMFMediaBuffer` are ONLY reused after
//! querying the COM `IUnknown` reference count (`AddRef` + `Release`) and proving that:
//! - `sample` has refcount == 1 (owned exclusively by this pool)
//! - `buffer` has refcount == 2 (owned exclusively by `sample` + our temporary local handle)
//!
//! Thus no async hardware MFT (NVENC) or `IMFSinkWriter` thread can possibly be reading it.

use crate::EncodeError;
use std::ffi::c_void;
use windows::Win32::Media::MediaFoundation::{
    IMFSample, MFCreateMemoryBuffer, MFCreateSample, MFShutdown,
};
use windows::core::Interface;

/// RAII guard that calls `MFShutdown()` ONLY AFTER every Media Foundation COM object
/// (`IMFTransform`, `IMFSample`, `IMFDXGIDeviceManager`, `IMFSinkWriter`) has been released.
///
/// Always place `_mf_guard: MfSessionGuard` as the **VERY LAST** field of any encoder struct
/// so Rust's top-to-bottom field drop order guarantees zero use-after-`MFShutdown` crashes
/// when multiple hardware encoders tear down concurrently (e.g. dual 16:9 + 9:16 streaming).
pub(crate) struct MfSessionGuard;

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

struct PooledSample {
    sample: IMFSample,
    capacity: u32,
}

/// Reusable pool of Media Foundation input samples (`IMFSample` + backing `IMFMediaBuffer`).
pub struct MfSamplePool {
    slots: Vec<PooledSample>,
    max_slots: usize,
    reused_count: u64,
    alloc_count: u64,
}

impl MfSamplePool {
    pub fn new(max_slots: usize) -> Self {
        Self {
            slots: Vec::with_capacity(max_slots),
            max_slots: max_slots.max(1),
            reused_count: 0,
            alloc_count: 0,
        }
    }

    /// Number of times an existing pooled buffer was reused with zero COM allocations.
    pub fn reused_count(&self) -> u64 {
        self.reused_count
    }

    /// Number of times a fresh COM buffer had to be allocated.
    pub fn alloc_count(&self) -> u64 {
        self.alloc_count
    }

    /// Acquires an exclusively-owned `IMFSample` filled with `bytes`, `ts_hns`, and `dur_hns`.
    pub fn acquire_filled(
        &mut self,
        bytes: &[u8],
        ts_hns: i64,
        dur_hns: i64,
    ) -> Result<IMFSample, EncodeError> {
        let needed = bytes.len() as u32;

        // Fast path: scan pool for a slot exclusively owned by us (refcount == 1) with enough capacity.
        for slot in &self.slots {
            if slot.capacity >= needed
                && unsafe { com_refcount(slot.sample.as_raw()) == 1 }
                && let Ok(buf) = unsafe { slot.sample.GetBufferByIndex(0) }
                && unsafe { com_refcount(buf.as_raw()) == 2 }
            {
                unsafe {
                    let mut dst_ptr: *mut u8 = std::ptr::null_mut();
                    buf.Lock(&mut dst_ptr, None, None)
                        .map_err(|e| EncodeError::MediaFoundation(format!("Lock(pool): {e}")))?;
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
                    buf.Unlock()
                        .map_err(|e| EncodeError::MediaFoundation(format!("Unlock(pool): {e}")))?;
                    buf.SetCurrentLength(needed).map_err(|e| {
                        EncodeError::MediaFoundation(format!("SetCurrentLength(pool): {e}"))
                    })?;
                    slot.sample.SetSampleTime(ts_hns).map_err(|e| {
                        EncodeError::MediaFoundation(format!("SetSampleTime(pool): {e}"))
                    })?;
                    slot.sample.SetSampleDuration(dur_hns).map_err(|e| {
                        EncodeError::MediaFoundation(format!("SetSampleDuration(pool): {e}"))
                    })?;
                }
                self.reused_count += 1;
                return Ok(slot.sample.clone());
            }
        }

        // Cold path: allocate a fresh IMFSample + IMFMediaBuffer and retain in pool if under limit.
        let sample = unsafe {
            let mem = MFCreateMemoryBuffer(needed)
                .map_err(|e| EncodeError::MediaFoundation(format!("MFCreateMemoryBuffer: {e}")))?;
            let mut dst_ptr: *mut u8 = std::ptr::null_mut();
            mem.Lock(&mut dst_ptr, None, None)
                .map_err(|e| EncodeError::MediaFoundation(format!("Lock: {e}")))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
            mem.Unlock()
                .map_err(|e| EncodeError::MediaFoundation(format!("Unlock: {e}")))?;
            mem.SetCurrentLength(needed)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetCurrentLength: {e}")))?;

            let s = MFCreateSample()
                .map_err(|e| EncodeError::MediaFoundation(format!("MFCreateSample: {e}")))?;
            s.AddBuffer(&mem)
                .map_err(|e| EncodeError::MediaFoundation(format!("AddBuffer: {e}")))?;
            s.SetSampleTime(ts_hns)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetSampleTime: {e}")))?;
            s.SetSampleDuration(dur_hns)
                .map_err(|e| EncodeError::MediaFoundation(format!("SetSampleDuration: {e}")))?;
            s
        };

        self.alloc_count += 1;
        if self.slots.len() < self.max_slots {
            self.slots.push(PooledSample {
                sample: sample.clone(),
                capacity: needed,
            });
        } else if let Some(evict) = self
            .slots
            .iter_mut()
            .find(|s| s.capacity < needed && unsafe { com_refcount(s.sample.as_raw()) == 1 })
        {
            evict.sample = sample.clone();
            evict.capacity = needed;
        }
        Ok(sample)
    }
}

/// Queries the exact COM reference count of an `IUnknown*` by calling `AddRef` then `Release`.
///
/// Safety: `raw` must be a valid non-null COM interface pointer whose vtable begins with `IUnknown`
/// (`QueryInterface`, `AddRef`, `Release`).
#[inline]
pub(crate) unsafe fn com_refcount(raw: *mut c_void) -> u32 {
    if raw.is_null() {
        return 0;
    }
    unsafe {
        let vtable = *(raw as *const *const *const c_void);
        let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(*vtable.add(1));
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(*vtable.add(2));
        let _ = add_ref(raw);
        release(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    #[test]
    fn sample_pool_reuses_released_buffers_and_never_aliases_in_flight_samples() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).expect("MFStartup");
        }
        {
            let mut pool = MfSamplePool::new(4);
            let payload_a = vec![0xAAu8; 4096];
            let payload_b = vec![0xBBu8; 4096];

            // Hold s1 in flight -> s2 MUST allocate a distinct sample
            let s1 = pool.acquire_filled(&payload_a, 100, 333).expect("s1");
            let s2 = pool.acquire_filled(&payload_b, 200, 333).expect("s2");
            assert_ne!(s1.as_raw(), s2.as_raw(), "in-flight sample must never be aliased");
            assert_eq!(pool.alloc_count(), 2);
            assert_eq!(pool.reused_count(), 0);

            // Drop s1 -> next acquire MUST reuse s1's COM buffer with 0 new allocations!
            let s1_ptr = s1.as_raw();
            drop(s1);
            let s3 = pool.acquire_filled(&payload_a, 300, 333).expect("s3");
            assert_eq!(s3.as_raw(), s1_ptr, "released sample should be recycled");
            assert_eq!(pool.alloc_count(), 2);
            assert_eq!(pool.reused_count(), 1);
            drop(s2);
            drop(s3);
        }
        unsafe {
            let _ = MFShutdown();
        }
    }
}
