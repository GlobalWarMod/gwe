//! Optional per-cell puddle state in a local slot.

use gwe_render::rain_cover::RunoffSnapshot;
use gwe_save::{Reader, SaveError, Writer};

pub(super) const SECTION: &str = "Weather/Runoff";
pub(super) const VERSION: u32 = 1;
const MAX_EDGE: u16 = 1024;
// Width uses at most eleven bits. The high bit marks a second depth plane.
const LAYERED: u16 = 1 << 15;
const MAX_DEPTH: f32 = 32_768.0;
const QUANTA: f32 = u16::MAX as f32;
const HEADER_BYTES: usize = 36;

pub(super) fn encode(snapshot: &RunoffSnapshot) -> Result<Vec<u8>, String> {
    let [width, height] = snapshot.size.map(|edge| edge as u16);
    let count = usize::from(width) * usize::from(height);
    let layered = snapshot.depth.len() == 2 * count;
    if snapshot.size != [u32::from(width), u32::from(height)]
        || !valid_grid(width, height, snapshot.grid, snapshot.elapsed)
        || (!layered && snapshot.depth.len() != count)
        || snapshot.depth.iter().any(|&v| !(0.0..=MAX_DEPTH).contains(&v))
    {
        return Err(format!("{SECTION}: invalid live runoff field"));
    }

    let peak = snapshot.depth.iter().copied().fold(0.0_f32, f32::max);
    let cells_bytes = if peak > 0.0 { snapshot.depth.len() * 2 } else { 0 };
    let mut w = Writer::with_capacity(HEADER_BYTES + cells_bytes);
    w.u16(width | if layered { LAYERED } else { 0 });
    w.u16(height);
    for component in snapshot.grid {
        w.f32(component);
    }
    w.u64(snapshot.geometry);
    w.f32(peak);
    w.f32(snapshot.elapsed);
    if peak > 0.0 {
        for &depth in &snapshot.depth {
            w.u16((QUANTA * (depth / peak)).round() as u16);
        }
    }
    Ok(w.into_vec())
}

fn valid_grid(width: u16, height: u16, grid: [f32; 4], elapsed: f32) -> bool {
    (1..=MAX_EDGE).contains(&width)
        && (1..=MAX_EDGE).contains(&height)
        && grid.iter().all(|v| v.is_finite())
        && grid[2] > 0.0
        && grid[3] > 0.0
        && (0.0..=0.25).contains(&elapsed)
}

pub(super) fn decode(payload: &[u8]) -> Result<RunoffSnapshot, String> {
    let mut r = Reader::new(payload);
    let read = |error: SaveError| format!("{SECTION}: {error}");
    let packed_width = r.u16().map_err(read)?;
    let width = packed_width & !LAYERED;
    let planes = if packed_width & LAYERED != 0 { 2 } else { 1 };
    let height = r.u16().map_err(read)?;
    let grid = [
        r.f32().map_err(read)?,
        r.f32().map_err(read)?,
        r.f32().map_err(read)?,
        r.f32().map_err(read)?,
    ];
    let geometry = r.u64().map_err(read)?;
    let peak = r.f32().map_err(read)?;
    let elapsed = r.f32().map_err(read)?;
    if !valid_grid(width, height, grid, elapsed) || !(0.0..=MAX_DEPTH).contains(&peak) {
        return Err(format!("{SECTION}: invalid grid, peak depth or step phase"));
    }
    let count = planes * usize::from(width) * usize::from(height);
    let expected = if peak > 0.0 { count * 2 } else { 0 };
    if r.remaining() != expected {
        return Err(format!("{SECTION}: invalid cell payload length"));
    }
    let depth = if peak > 0.0 {
        let mut depth = Vec::with_capacity(count);
        let mut has_peak = false;
        for _ in 0..count {
            let value = r.u16().map_err(read)?;
            has_peak |= value == u16::MAX;
            depth.push(peak * (f32::from(value) / QUANTA));
        }
        if !has_peak {
            return Err(format!("{SECTION}: cell depths do not contain the declared peak"));
        }
        depth
    } else {
        vec![0.0; count]
    };
    Ok(RunoffSnapshot {
        size: [u32::from(width), u32::from(height)],
        grid,
        geometry,
        elapsed,
        depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runoff_codec_round_trips_wet_and_dry_cells() {
        let mut snapshot = RunoffSnapshot {
            size: [2, 2],
            grid: [-5.0, 7.0, 2.0, 0.325],
            geometry: 17,
            elapsed: 0.125,
            depth: vec![0.0, 0.01, 0.031, 0.06],
        };
        let payload = encode(&snapshot).unwrap();
        let result = decode(&payload).unwrap();
        assert_eq!(result.size, snapshot.size);
        assert_eq!(result.geometry, snapshot.geometry);
        assert_eq!(result.elapsed, snapshot.elapsed);
        assert_eq!(result.grid, snapshot.grid);
        for (decoded, original) in result.depth.into_iter().zip(&snapshot.depth) {
            assert!((decoded - original).abs() <= 0.06 / QUANTA);
        }

        assert!(decode(&payload[..payload.len() - 1]).is_err());
        let mut malformed = payload;
        malformed[0..2].copy_from_slice(&0u16.to_le_bytes());
        assert!(decode(&malformed).is_err());
        snapshot.elapsed = f32::NAN;
        assert!(encode(&snapshot).is_err());

        snapshot.elapsed = 0.0;
        snapshot.depth.fill(0.0);
        let payload = encode(&snapshot).unwrap();
        assert_eq!(payload.len(), HEADER_BYTES);
        assert_eq!(decode(&payload).unwrap().depth, snapshot.depth);

        snapshot.depth.extend_from_slice(&[0.0, 0.02, 0.0, 0.06]);
        let payload = encode(&snapshot).unwrap();
        assert_eq!(payload.len(), HEADER_BYTES + 2 * snapshot.depth.len());
        let restored = decode(&payload).unwrap();
        assert_eq!(restored.size, snapshot.size);
        assert_eq!(restored.depth.len(), snapshot.depth.len());
        for (decoded, original) in restored.depth.into_iter().zip(&snapshot.depth) {
            assert!((decoded - original).abs() <= 0.06 / QUANTA);
        }
        snapshot.depth.fill(0.0);
        assert_eq!(decode(&encode(&snapshot).unwrap()).unwrap().depth, snapshot.depth);
    }
}
