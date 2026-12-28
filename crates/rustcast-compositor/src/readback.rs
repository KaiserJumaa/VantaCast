//! Non-blocking double-buffered GPU canvas readback (`COPY_SRC` -> `MAP_READ`).
//!
//! Uses a 2-slot ping-pong staging ring so reading composited frames for hardware encoding
//! never stalls the GPU render pipeline or adds in-game input delay.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// WebGPU / wgpu requires `copy_texture_to_buffer` row stride to be a multiple of 256 bytes.
pub const COPY_BYTES_PER_ROW_ALIGNMENT: u32 = 256;

/// Returns the 256-byte-aligned row stride in bytes for an RGBA8 texture of `width` pixels.
pub fn aligned_bytes_per_row(width: u32) -> u32 {
    let unpadded = width.saturating_mul(4);
    let rem = unpadded % COPY_BYTES_PER_ROW_ALIGNMENT;
    if rem == 0 {
        unpadded
    } else {
        unpadded + (COPY_BYTES_PER_ROW_ALIGNMENT - rem)
    }
}

/// Copies rows from a 256-byte-aligned GPU staging buffer into a tightly packed RGBA8 `Vec<u8>`.
pub fn strip_row_padding(
    src: &[u8],
    padded_bytes_per_row: u32,
    width: u32,
    height: u32,
    dst: &mut Vec<u8>,
) -> bool {
    let unpadded = (width as usize).saturating_mul(4);
    let padded = padded_bytes_per_row as usize;
    let rows = height as usize;
    if unpadded == 0 || rows == 0 || padded < unpadded || src.len() < padded * rows {
        return false;
    }

    dst.clear();
    dst.reserve(unpadded * rows);
    if padded == unpadded {
        dst.extend_from_slice(&src[..unpadded * rows]);
    } else {
        for y in 0..rows {
            let start = y * padded;
            dst.extend_from_slice(&src[start..start + unpadded]);
        }
    }
    true
}

struct ReadbackSlot {
    buffer: wgpu::Buffer,
    mapped: Arc<AtomicBool>,
    in_flight: bool,
    pts_us: u64,
}

/// Non-blocking 2-slot ping-pong GPU readback ring for the composited canvas texture.
pub struct CanvasReadback {
    size: [u32; 2],
    padded_bytes_per_row: u32,
    slots: [ReadbackSlot; 2],
}

impl CanvasReadback {
    pub fn new(device: &wgpu::Device, size: [u32; 2]) -> Self {
        let size = [size[0].max(16), size[1].max(16)];
        let padded = aligned_bytes_per_row(size[0]);
        let byte_len = (padded as u64) * (size[1] as u64);

        let make_slot = |idx: usize| ReadbackSlot {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(if idx == 0 {
                    "rustcast_readback_0"
                } else {
                    "rustcast_readback_1"
                }),
                size: byte_len,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            mapped: Arc::new(AtomicBool::new(false)),
            in_flight: false,
            pts_us: 0,
        };

        Self {
            size,
            padded_bytes_per_row: padded,
            slots: [make_slot(0), make_slot(1)],
        }
    }

    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    /// Submits an async DMA copy of `output_texture` into any free staging slot,
    /// and harvests the oldest completed mapped slot without ever blocking or deadlocking
    /// when GPU frames complete out-of-phase under heavy game load.
    pub fn step(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        output_texture: &wgpu::Texture,
        pts_us: u64,
        out_rgba: &mut Vec<u8>,
    ) -> Option<([u32; 2], u64)> {
        // Non-blocking poll so completed map callbacks fire without stalling.
        let _ = device.poll(wgpu::PollType::Poll);

        // 1. Harvest the oldest ready slot across ALL slots (never deadlocks if a GPU frame takes >16ms!)
        let ready_idx = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.in_flight && s.mapped.load(Ordering::Acquire))
            .min_by_key(|(_, s)| s.pts_us)
            .map(|(i, _)| i);

        let mut harvested = None;
        if let Some(idx) = ready_idx {
            let slot = &mut self.slots[idx];
            if let Ok(view) = slot.buffer.slice(..).get_mapped_range()
                && strip_row_padding(
                    &view,
                    self.padded_bytes_per_row,
                    self.size[0],
                    self.size[1],
                    out_rgba,
                )
            {
                harvested = Some((self.size, slot.pts_us));
            }
            slot.buffer.unmap();
            slot.mapped.store(false, Ordering::Release);
            slot.in_flight = false;
        }

        // 2. Enqueue a fresh async GPU->staging copy into ANY free slot
        if let Some(slot) = self.slots.iter_mut().find(|s| !s.in_flight) {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustcast_readback_copy"),
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: output_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &slot.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(self.padded_bytes_per_row),
                        rows_per_image: Some(self.size[1]),
                    },
                },
                wgpu::Extent3d {
                    width: self.size[0],
                    height: self.size[1],
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(std::iter::once(encoder.finish()));

            slot.pts_us = pts_us;
            slot.in_flight = true;
            slot.mapped.store(false, Ordering::Release);
            let mapped_flag = Arc::clone(&slot.mapped);
            slot.buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |res| {
                    if res.is_ok() {
                        mapped_flag.store(true, Ordering::Release);
                    }
                });
        }

        harvested
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_bytes_per_row_rounds_up_to_256() {
        assert_eq!(aligned_bytes_per_row(1920), 7680); // already multiple of 256
        assert_eq!(aligned_bytes_per_row(1080), 4352); // 4320 -> 4352
        assert_eq!(aligned_bytes_per_row(10), 256);
    }

    #[test]
    fn strip_row_padding_removes_trailing_alignment_bytes() {
        // 2x2 image (8 bytes/row unpadded, 12 bytes/row padded)
        let padded = [
            1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, // row 0 + 4 pad bytes
            9, 10, 11, 12, 13, 14, 15, 16, 88, 88, 88, 88, // row 1 + 4 pad bytes
        ];
        let mut out = Vec::new();
        assert!(strip_row_padding(&padded, 12, 2, 2, &mut out));
        assert_eq!(
            out,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }
}
