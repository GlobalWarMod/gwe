use std::collections::BTreeSet;

use crate::{NetError, NetReader, NetWriter};

/// Pelvis, spine, head, left/right upper arm, and left/right thigh.
pub const RAGDOLL_PARTS: usize = 7;
/// Maximum number of corpse poses retained in one level.
pub const MAX_RAGDOLL_POSES: usize = 64;

/// World-space rigid transform of one simulated body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RagdollPart {
    pub position: [f32; 3],
    /// Normalized quaternion in XYZW order.
    pub rotation: [f32; 4],
}

/// Pose of one NPC death.
#[derive(Clone, Debug, PartialEq)]
pub struct RagdollPose {
    /// Simulation id and incarnation, as reported by NPC presentation.
    pub identity: (u32, u32),
    pub born: u64,
    pub parts: [RagdollPart; RAGDOLL_PARTS],
}

/// Complete set of authoritative poses at a world tick.
#[derive(Clone, Debug, PartialEq)]
pub struct RagdollSnapshot {
    pub tick: u64,
    pub poses: Vec<RagdollPose>,
}

/// Changes since the preceding update on the reliable ordered ragdoll stream.
#[derive(Clone, Debug, PartialEq)]
pub struct RagdollDelta {
    pub tick: u64,
    pub poses: Vec<RagdollPose>,
    pub removed: Vec<(u32, u32)>,
}

impl RagdollSnapshot {
    pub fn validate(&self) -> Result<(), NetError> {
        validate_poses(self.tick, &self.poses).map(|_| ())
    }
}

impl RagdollDelta {
    pub fn validate(&self) -> Result<(), NetError> {
        let mut identities = validate_poses(self.tick, &self.poses)?;
        validate_count(self.removed.len())?;
        if self.removed.iter().any(|id| !identities.insert(*id)) {
            return Err(NetError::InvalidRagdollPose);
        }
        Ok(())
    }

    pub(crate) fn encode(&self, w: &mut NetWriter) {
        w.write_u64_le(self.tick);
        w.write_varint_u32(self.poses.len() as u32);
        for pose in &self.poses {
            write_identity(w, pose.identity);
            w.write_u64_le(pose.born);
            for part in &pose.parts {
                for value in part.position.into_iter().chain(part.rotation) {
                    w.write_f32(value);
                }
            }
        }
        w.write_varint_u32(self.removed.len() as u32);
        for &identity in &self.removed {
            write_identity(w, identity);
        }
    }

    pub(crate) fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let tick = r.read_u64_le()?;
        let count = validate_count(r.read_varint_u32()? as usize)?;
        let mut poses = Vec::with_capacity(count);
        for _ in 0..count {
            let identity = read_identity(r)?;
            let born = r.read_u64_le()?;
            let mut parts = [RagdollPart {
                position: [0.0; 3],
                rotation: [0.0; 4],
            }; RAGDOLL_PARTS];
            for part in &mut parts {
                for value in part.position.iter_mut().chain(&mut part.rotation) {
                    *value = r.read_f32()?;
                }
            }
            poses.push(RagdollPose {
                identity,
                born,
                parts,
            });
        }
        let count = validate_count(r.read_varint_u32()? as usize)?;
        let mut removed = Vec::with_capacity(count);
        for _ in 0..count {
            removed.push(read_identity(r)?);
        }
        let delta = Self {
            tick,
            poses,
            removed,
        };
        delta.validate()?;
        Ok(delta)
    }
}

fn validate_poses(tick: u64, poses: &[RagdollPose]) -> Result<BTreeSet<(u32, u32)>, NetError> {
    validate_count(poses.len())?;
    let mut identities = BTreeSet::new();
    for pose in poses {
        if pose.born > tick || !identities.insert(pose.identity) {
            return Err(NetError::InvalidRagdollPose);
        }
        for part in &pose.parts {
            let norm: f32 = part.rotation.iter().map(|value| value * value).sum();
            if !part.position.iter().all(|value| value.is_finite())
                || !(0.999..=1.001).contains(&norm)
            {
                return Err(NetError::InvalidRagdollPose);
            }
        }
    }
    Ok(identities)
}

fn validate_count(count: usize) -> Result<usize, NetError> {
    if count > MAX_RAGDOLL_POSES {
        return Err(NetError::CountLimit {
            what: "ragdoll poses",
            count,
            max: MAX_RAGDOLL_POSES,
        });
    }
    Ok(count)
}

fn write_identity(w: &mut NetWriter, identity: (u32, u32)) {
    w.write_u32_le(identity.0);
    w.write_u32_le(identity.1);
}

fn read_identity(r: &mut NetReader<'_>) -> Result<(u32, u32), NetError> {
    Ok((r.read_u32_le()?, r.read_u32_le()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetMessage;

    #[test]
    fn ragdoll_envelope_roundtrips_and_rejects_invalid_transforms() {
        let mut delta = RagdollDelta {
            tick: 110,
            poses: vec![RagdollPose {
                identity: (1, 2),
                born: 90,
                parts: [RagdollPart {
                    position: [1.0, 2.0, 3.0],
                    rotation: [0.0, 0.0, 0.0, 1.0],
                }; RAGDOLL_PARTS],
            }],
            removed: vec![(1, 1)],
        };
        let message = NetMessage::RagdollDelta(delta.clone());
        let encoded = message.encode_envelope();
        assert_eq!(NetMessage::decode_envelope(&encoded).unwrap(), message);

        delta.poses[0].parts[0].position[0] = f32::NAN;
        let encoded = NetMessage::RagdollDelta(delta).encode_envelope();
        assert_eq!(
            NetMessage::decode_envelope(&encoded),
            Err(NetError::InvalidRagdollPose)
        );
    }
}
