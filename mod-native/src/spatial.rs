//! Clean-room 3D distance attenuation and constant-power stereo panning for Minecraft coordinates.

use core::f32::consts::{FRAC_PI_4, FRAC_1_SQRT_2};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vec3 {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListenerPose {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw_deg: f32,
}

impl ListenerPose {
    pub fn pos(self) -> Vec3 {
        Vec3 {
            x: self.x,
            y: self.y,
            z: self.z,
        }
    }
}

pub fn distance_3d(a: Vec3, b: Vec3) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    let dz = a.z - b.z;
    ((dx * dx + dy * dy + dz * dz).sqrt()) as f32
}

/// Linear distance attenuation in `[0.0, 1.0]`. Returns `0.0` when beyond `max_distance`.
pub fn compute_distance_attenuation(listener: Vec3, source: Vec3, max_distance: f32) -> f32 {
    if max_distance <= 0.0 {
        return 0.0;
    }
    let d = distance_3d(listener, source);
    if d >= max_distance {
        return 0.0;
    }
    (1.0 - d / max_distance).clamp(0.0, 1.0)
}

/// Constant-power `[left, right]` stereo gains in `[0.0, 1.0]` for Minecraft coordinates
/// (`yaw = 0` faces `+Z`, `yaw = 90` faces `-X`, `yaw = -90` faces `+X`, `yaw = 180` faces `-Z`).
pub fn compute_stereo_pan_gains(listener: ListenerPose, source: Vec3) -> [f32; 2] {
    let dx = source.x - listener.x;
    let dz = source.z - listener.z;
    let horiz = (dx * dx + dz * dz).sqrt();
    if horiz < 1e-4 {
        return [FRAC_1_SQRT_2, FRAC_1_SQRT_2];
    }

    // Right-hand ear vector in XZ plane: (-cos(yaw), -sin(yaw))
    let yaw_rad = listener.yaw_deg.to_radians() as f64;
    let right_x = -yaw_rad.cos();
    let right_z = -yaw_rad.sin();
    let ux = dx / horiz;
    let uz = dz / horiz;
    let raw_pan = (ux * right_x + uz * right_z).clamp(-1.0, 1.0) as f32;

    let vertical_damp = 1.0 - ((listener.y - source.y).abs() as f32 / 32.0).min(1.0);
    let pan = raw_pan * vertical_damp;
    let angle = (pan * 0.7 + 1.0) * FRAC_PI_4;
    [angle.cos(), angle.sin()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attenuation_and_pan_behave_accurately() {
        let listener = ListenerPose {
            x: 0.0,
            y: 64.0,
            z: 0.0,
            yaw_deg: 0.0, // facing +Z, right ear toward -X
        };
        assert!((compute_distance_attenuation(listener.pos(), Vec3 { x: 0.0, y: 64.0, z: 24.0 }, 48.0) - 0.5).abs() < 1e-5);
        assert_eq!(compute_distance_attenuation(listener.pos(), Vec3 { x: 48.0, y: 64.0, z: 0.0 }, 48.0), 0.0);

        let front = compute_stereo_pan_gains(listener, Vec3 { x: 0.0, y: 64.0, z: 10.0 });
        assert!((front[0] - front[1]).abs() < 1e-5);

        let right = compute_stereo_pan_gains(listener, Vec3 { x: -10.0, y: 64.0, z: 0.0 });
        assert!(right[1] > right[0]);

        let left = compute_stereo_pan_gains(listener, Vec3 { x: 10.0, y: 64.0, z: 0.0 });
        assert!(left[0] > left[1]);
    }
}
