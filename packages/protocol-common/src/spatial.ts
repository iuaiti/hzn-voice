/**
 * 3D proximity attenuation and constant-power stereo panning math.
 * Independent clean-room implementation.
 */

export interface Vec3 {
  x: number;
  y: number;
  z: number;
}

export interface ListenerPose {
  x: number;
  y: number;
  z: number;
  yawDeg: number;
}

export function normalizeAngleDeg(angle: number): number {
  let a = angle % 360;
  if (a <= -180) {
    a += 360;
  } else if (a > 180) {
    a -= 360;
  }
  return a;
}

export function distance3D(a: Vec3, b: Vec3): number {
  const dx = a.x - b.x;
  const dy = a.y - b.y;
  const dz = a.z - b.z;
  return Math.hypot(dx, dy, dz);
}

/**
 * Linear distance attenuation in [0, 1]. Returns 0 when beyond maxDistance.
 */
export function computeDistanceAttenuation(
  listener: Vec3,
  source: Vec3,
  maxDistance: number,
): number {
  if (maxDistance <= 0) {
    return 0;
  }
  const d = distance3D(listener, source);
  if (d >= maxDistance) {
    return 0;
  }
  return Math.max(0, 1 - d / maxDistance);
}

/**
 * Constant-power left/right stereo gains in [0, 1] for Minecraft's coordinate system
 * (yaw = 0 faces +Z, yaw = 90 faces -X, yaw = -90 faces +X, yaw = 180 faces -Z).
 */
export function computeStereoPanGains(
  listener: ListenerPose,
  source: Vec3,
): [number, number] {
  const dx = source.x - listener.x;
  const dz = source.z - listener.z;
  const horizDist = Math.hypot(dx, dz);
  if (horizDist < 1e-4) {
    return [Math.SQRT1_2, Math.SQRT1_2];
  }

  // Minecraft forward vector from yawDeg: (-sin(yaw), cos(yaw))
  // Right-hand ear vector in XZ plane: (-cos(yaw), -sin(yaw))
  const yawRad = (listener.yawDeg * Math.PI) / 180;
  const rightX = -Math.cos(yawRad);
  const rightZ = -Math.sin(yawRad);
  const ux = dx / horizDist;
  const uz = dz / horizDist;
  // pan in [-1 (left), +1 (right)]
  const rawPan = Math.max(-1, Math.min(1, ux * rightX + uz * rightZ));
  // Attenuate stereo separation smoothly when speaker is directly above/below listener.
  const verticalDamp = 1 - Math.min(Math.abs(listener.y - source.y) / 32, 1);
  const pan = rawPan * verticalDamp;

  // Constant-power panning law: theta in [0, pi/2], center at pi/4 -> (0.707, 0.707)
  // Clamp pan influence slightly so hard-left/right still retains subtle crossfeed (15%).
  const angle = ((pan * 0.7 + 1) * Math.PI) / 4;
  return [Math.cos(angle), Math.sin(angle)];
}
