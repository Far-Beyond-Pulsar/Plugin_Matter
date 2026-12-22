//! The brush's swept shape between two pointer samples.
//!
//! A pointer reports poses (position and heading) far apart when it moves fast.
//! The stroke between two of them is drawn as dabs a fixed fraction of the
//! brush apart, whatever the speed, with the heading turning from the previous
//! pose to the current one. So a fast stroke covers the same shape as a slow
//! one over the same path.
//!
//! The cost is bounded: only the part of a segment that can reach the canvas is
//! dabbed, so one segment never gives more dabs than the canvas diagonal
//! divided by the dab spacing, however far apart its ends are.

use std::collections::VecDeque;
use std::f32::consts::{PI, TAU};

use gpui::Point;

/// Number of recent positions kept for direction averaging.
/// A longer window gives more stable rotation at the cost of a small lag.
const DIR_WINDOW: usize = 12;

/// One placement of the brush mask.
#[derive(Debug, Clone, Copy)]
pub struct Dab {
    /// Canvas-space centre.
    pub pos: Point<f32>,
    /// Stroke heading in radians (0 = right, π/2 = down).
    pub angle: f32,
}

/// The farthest a square brush of `size` reaches from its centre, at any
/// rotation.
pub fn reach(size: f32) -> f32 {
    size.max(1.0) * std::f32::consts::FRAC_1_SQRT_2
}

/// What a stroke carries from one pointer sample to the next.
pub struct Sweep {
    /// Stroke direction. Stored as a vector, not an angle, to avoid
    /// wrap-around at ±π.
    dir: [f32; 2],
    /// Recent canvas-space positions, for a direction steadier than one delta.
    positions: VecDeque<Point<f32>>,
    /// Smoothed speed in brush diameters per pointer sample.
    speed: f32,
    /// Distance travelled since the last dab.
    carry: f32,
}

impl Sweep {
    /// A new stroke, heading where the last one did.
    pub fn new(dir: [f32; 2]) -> Self {
        Self {
            dir,
            positions: VecDeque::with_capacity(DIR_WINDOW),
            speed: 0.0,
            carry: 0.0,
        }
    }

    pub fn direction(&self) -> [f32; 2] {
        self.dir
    }

    /// Smoothed speed in brush diameters per pointer sample.
    pub fn speed(&self) -> f32 {
        self.speed
    }

    /// The dab that starts a stroke.
    pub fn seed(&self, pos: Point<f32>) -> Dab {
        Dab {
            pos,
            angle: self.dir[1].atan2(self.dir[0]),
        }
    }

    /// The dabs covering the movement from `from` to `to`. `canvas` is the
    /// painted area's size; dabs that cannot reach it are left out.
    pub fn segment(
        &mut self,
        from: Point<f32>,
        to: Point<f32>,
        size: f32,
        spacing: f32,
        canvas: [f32; 2],
    ) -> Vec<Dab> {
        let dx = to.x - from.x;
        let dy = to.y - from.y;
        let dist = (dx * dx + dy * dy).sqrt();
        if !dist.is_finite() || dist < 0.01 {
            return Vec::new();
        }
        let along = [dx / dist, dy / dist];

        let start_angle = self.dir[1].atan2(self.dir[0]);
        self.turn_towards(to, along, dist, size);
        let end_angle = self.dir[1].atan2(self.dir[0]);
        // The shorter way round.
        let turn = (end_angle - start_angle + PI).rem_euclid(TAU) - PI;
        // The turn completes within one brush length, like a dragged brush.
        let turn_length = dist.min(size.max(0.01));

        const SPEED_ALPHA: f32 = 0.35;
        let speed = dist / size.max(1.0);
        self.speed += (speed - self.speed) * SPEED_ALPHA;

        let min_step = (size * 0.15).max(0.25);
        let max_step = (size * 0.70).max(min_step);
        let step = (size * spacing).clamp(min_step, max_step);

        let carry = self.carry.clamp(0.0, (step - 0.001).max(0.0));
        let first = step - carry;
        // Dabs fall at `first + k * step`, `k` in `0..count`.
        let count = if first <= dist {
            ((dist - first) / step).floor() + 1.0
        } else {
            0.0
        };
        self.carry = if count > 0.0 {
            (dist - first - (count - 1.0) * step).max(0.0)
        } else {
            carry + dist
        };

        let Some((enter, leave)) = clip(from, along, dist, reach(size), canvas) else {
            return Vec::new();
        };
        let begin = ((enter - first) / step).ceil().max(0.0);
        let end = (((leave - first) / step).floor() + 1.0).min(count);
        let dabs = (end - begin).max(0.0) as usize;

        (0..dabs)
            .map(|i| {
                let offset = first + (begin + i as f32) * step;
                let t = (offset / turn_length).clamp(0.0, 1.0);
                Dab {
                    pos: Point::new(from.x + along[0] * offset, from.y + along[1] * offset),
                    angle: start_angle + turn * t,
                }
            })
            .collect()
    }

    /// Update the heading for a movement of `dist` along `along`, ending at `to`.
    fn turn_towards(&mut self, to: Point<f32>, along: [f32; 2], dist: f32, size: f32) {
        if self.positions.len() >= DIR_WINDOW {
            self.positions.pop_front();
        }
        self.positions.push_back(to);

        // The trend over the whole window, so a straight line stays straight
        // even if individual input samples are jittery.
        const MIN_MOVE: f32 = 1.0; // canvas pixels; below this, keep the heading
        if self.positions.len() >= 2 && dist >= MIN_MOVE {
            let oldest = self.positions[0];
            let tdx = to.x - oldest.x;
            let tdy = to.y - oldest.y;
            let len = (tdx * tdx + tdy * tdy).sqrt();
            if len > 0.1 {
                // Light smoothing on top of the windowed trend.
                const ALPHA: f32 = 0.20;
                self.dir[0] += (tdx / len - self.dir[0]) * ALPHA;
                self.dir[1] += (tdy / len - self.dir[1]) * ALPHA;
            }
        }
        // A movement longer than the brush has a well measured heading of its
        // own, and too few samples for the smoothing to catch up with it.
        let follow = (dist / size.max(1.0) - 0.5).clamp(0.0, 1.0);
        self.dir[0] += (along[0] - self.dir[0]) * follow;
        self.dir[1] += (along[1] - self.dir[1]) * follow;

        let len = (self.dir[0] * self.dir[0] + self.dir[1] * self.dir[1]).sqrt();
        self.dir = if len > 0.0001 {
            [self.dir[0] / len, self.dir[1] / len]
        } else {
            along
        };
    }
}

/// The distances along the segment between which a brush of `reach` touches the
/// canvas, or `None` if it never does.
fn clip(
    from: Point<f32>,
    along: [f32; 2],
    dist: f32,
    reach: f32,
    canvas: [f32; 2],
) -> Option<(f32, f32)> {
    let mut enter = 0.0f32;
    let mut leave = dist;
    for (start, step, size) in [(from.x, along[0], canvas[0]), (from.y, along[1], canvas[1])] {
        let (min, max) = (-reach, size + reach);
        if step.abs() < 1e-6 {
            if start < min || start > max {
                return None;
            }
        } else {
            let a = (min - start) / step;
            let b = (max - start) / step;
            enter = enter.max(a.min(b));
            leave = leave.min(a.max(b));
        }
    }
    (enter <= leave).then_some((enter, leave))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brush_engine::{stamp_into_wet, BrushMask};

    const CANVAS: [f32; 2] = [256.0, 256.0];

    #[test]
    fn a_fast_brush_leaves_a_continuous_trail() {
        let mask = BrushMask::default_round();
        let size = 32.0;
        let mut sweep = Sweep::new([1.0, 0.0]);
        let mut wet = vec![0u8; 256 * 256 * 4];
        let from = Point::new(20.0, 128.0);
        let mut dabs = vec![sweep.seed(from)];
        // Almost seven brush diameters in one pointer sample.
        dabs.extend(sweep.segment(from, Point::new(236.0, 128.0), size, 0.20, CANVAS));
        for dab in dabs {
            stamp_into_wet(
                &mut wet, &mask, dab.pos, size, size, dab.angle, 1.0, 1.0, [255; 4], 0, 0,
            );
        }
        for x in 20..=228 {
            let alpha = wet[(128 * 256 + x) * 4 + 3];
            assert!(alpha > 150, "gap in the trail at x = {x}: alpha {alpha}");
        }
    }

    #[test]
    fn dabs_do_not_depend_on_how_fast_the_path_was_travelled() {
        let from = Point::new(10.0, 40.0);
        let to = Point::new(210.0, 40.0);
        let fast = Sweep::new([1.0, 0.0]).segment(from, to, 20.0, 0.20, CANVAS);

        let mut sweep = Sweep::new([1.0, 0.0]);
        let mut slow = Vec::new();
        for i in 0..80 {
            let at = |i: i32| Point::new(10.0 + i as f32 * 2.5, 40.0);
            slow.extend(sweep.segment(at(i), at(i + 1), 20.0, 0.20, CANVAS));
        }

        assert_eq!(fast.len(), 50);
        assert_eq!(slow.len(), fast.len());
        for (a, b) in fast.iter().zip(&slow) {
            assert!((a.pos.x - b.pos.x).abs() < 0.01, "{:?} {:?}", a.pos, b.pos);
        }
    }

    #[test]
    fn a_huge_jump_costs_no_more_than_crossing_the_canvas() {
        let mut sweep = Sweep::new([1.0, 0.0]);
        let dabs = sweep.segment(
            Point::new(-1.0e6, 50.0),
            Point::new(1.0e6, 50.0),
            20.0,
            0.20,
            CANVAS,
        );
        let limit = ((CANVAS[0] + 2.0 * reach(20.0)) / 4.0) as usize + 1;
        assert!(!dabs.is_empty() && dabs.len() <= limit, "{}", dabs.len());
        assert!(sweep
            .segment(
                Point::new(0.0, 5000.0),
                Point::new(1.0e6, 5000.0),
                20.0,
                0.20,
                CANVAS,
            )
            .is_empty());
    }

    #[test]
    fn a_fast_turn_rotates_the_brush_from_the_old_heading_to_the_new() {
        let mut sweep = Sweep::new([1.0, 0.0]);
        let from = Point::new(100.0, 10.0);
        let dabs = sweep.segment(from, Point::new(100.0, 210.0), 40.0, 0.20, CANVAS);
        let down = std::f32::consts::FRAC_PI_2;
        for pair in dabs.windows(2) {
            assert!(pair[1].angle >= pair[0].angle);
        }
        assert!(dabs[0].angle > 0.0 && dabs[0].angle < down);
        assert!((dabs.last().unwrap().angle - down).abs() < 1e-4);
    }
}
