//! Native Tracy GPU lane. Keep raw ticks here, before the RHI converts
//! them to milliseconds. The renderer still reports per-pass plots.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gwe_profiler::tracy_client::{self, Client, GpuContext, GpuContextType, GpuSpan};

pub(super) struct Track {
    context: GpuContext,
    origin: i64,
    // Render submits once, then resolves the same timer set. Move the
    // span into that resolve's callback, never into a timer-set-wide FIFO.
    submitted: Mutex<Option<Frame>>,
}

impl Track {
    /// One clock reference at timer creation. Use a separate staging
    /// buffer so even a timeout leaves the render readback ring untouched.
    pub(super) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        backend: wgpu::Backend,
        queries: &wgpu::QuerySet,
        resolve: &wgpu::Buffer,
    ) -> Option<Arc<Self>> {
        if !gwe_profiler::mode().emits_tracy() {
            return None;
        }
        let client = Client::running()?;
        let (name, ty) = match backend {
            wgpu::Backend::Vulkan => ("GWE Vulkan", GpuContextType::Vulkan),
            wgpu::Backend::Dx12 => ("GWE Direct3D 12", GpuContextType::Direct3D12),
            _ => return None,
        };
        let period = queue.get_timestamp_period();
        if !period.is_finite() || period <= 0.0 {
            return None;
        }
        let _z = gwe_profiler::tracy_zone!("rhi/tracy_calibrate");
        let read = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gwe-tracy-clock"),
            size: 8,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gwe-tracy-clock"),
        });
        encoder.write_timestamp(queries, 0);
        encoder.resolve_query_set(queries, 0..1, resolve, 0);
        encoder.copy_buffer_to_buffer(resolve, 0, &read, 0, 8);
        let index = queue.submit([encoder.finish()])?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        read.slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(Duration::from_secs(1)),
            })
            .ok()?;
        rx.try_recv().ok()?.ok()?;
        let origin = timestamp(&read.slice(..).get_mapped_range().ok()?, 0)?;
        let context = client
            .new_gpu_context(Some(name), ty, origin, period)
            .ok()?;
        read.unmap();
        Some(Arc::new(Self {
            context,
            origin,
            submitted: Mutex::new(None),
        }))
    }

    pub(super) fn take(&self) -> Option<Frame> {
        self.submitted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

/// Encoders run in parallel. Merge their endpoints in queue order, never
/// by numeric query ID (secondary views precede Primary).
#[derive(Default)]
pub(super) struct Bounds {
    track: Option<Arc<Track>>,
    first: u32,
    last: u32,
    mixed: bool,
}

impl Bounds {
    pub(super) fn mark(&mut self, track: &Arc<Track>, index: u32) {
        if let Some(first) = &self.track {
            self.mixed |= !Arc::ptr_eq(first, track);
        } else {
            self.track = Some(track.clone());
            self.first = index;
        }
        self.last = index;
    }

    pub(super) fn append(&mut self, other: &Self) {
        if let Some(track) = &other.track {
            self.mark(track, other.first);
            self.last = other.last;
            self.mixed |= other.mixed;
        }
    }

    pub(super) fn submit(self, submit: impl FnOnce()) {
        let Some(track) = self.track else {
            return submit();
        };
        let mut span =
            if !self.mixed && self.first != self.last && gwe_profiler::mode().emits_tracy() {
                track
                    .context
                    .span(tracy_client::span_location!("Render"))
                    .ok()
            } else {
                None
            };
        submit();
        if let Some(s) = &mut span {
            s.end_zone();
        }
        *track.submitted.lock().unwrap_or_else(|p| p.into_inner()) = span.map(|span| Frame {
            span,
            first: self.first,
            last: self.last,
            origin: track.origin,
        });
    }
}

pub(super) struct Frame {
    span: GpuSpan,
    first: u32,
    last: u32,
    origin: i64,
}

fn timestamp(bytes: &[u8], index: u32) -> Option<i64> {
    let offset = index as usize * 8;
    let tick = i64::from_le_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?);
    (tick > 0).then_some(tick)
}

impl Frame {
    /// Called only on a successful map of the matching submission. On
    /// abort/failure Tracy's span guard releases the pending query IDs.
    pub(super) fn upload(self, buffer: &wgpu::Buffer) {
        let Ok(data) = buffer.slice(..).get_mapped_range() else {
            return;
        };
        if let (Some(a), Some(b)) = (timestamp(&data, self.first), timestamp(&data, self.last)) {
            if a >= self.origin && b > a {
                self.span.upload_timestamp(a, b);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_missing_or_invalid_gpu_ticks() {
        let bytes = [0_i64, 123, -1].map(i64::to_le_bytes).concat();
        assert_eq!(timestamp(&bytes, 0), None);
        assert_eq!(timestamp(&bytes, 1), Some(123));
        assert_eq!(timestamp(&bytes, 2), None);
        assert_eq!(timestamp(&bytes, 3), None);
    }
}
