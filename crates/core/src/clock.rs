const RESYNC_NS: i64 = 2 * 1000 * 1000 * 1000;
const WINDOW_NS: u64 = 10 * 1000 * 1000 * 1000;
const SLEW_NS_PER_SEC: i64 = 1_000_000;

#[derive(Default)]
pub struct Clock {
    anchored: bool,
    offset_ns: i64,
    floor_ns: i64,
    window_min_ns: i64,
    window_start_ns: u64,
    previous_ns: u64,
}

impl Clock {
    pub fn timestamp(&mut self, pts_us: u64, now_ns: impl FnOnce() -> u64) -> u64 {
        let now = now_ns();
        let Some(pts_ns) = i64::try_from(pts_us).ok().and_then(|pts| pts.checked_mul(1000)) else {
            return now;
        };
        let arrival_ns = (now as i64).saturating_sub(pts_ns);
        if !self.anchored || arrival_ns.saturating_sub(self.offset_ns).unsigned_abs() > RESYNC_NS.unsigned_abs() {
            self.anchor(arrival_ns, now);
        } else {
            if arrival_ns < self.floor_ns {
                self.floor_ns = arrival_ns;
            }
            if now.saturating_sub(self.window_start_ns) > WINDOW_NS {
                self.floor_ns = self.window_min_ns;
                self.window_min_ns = arrival_ns;
                self.window_start_ns = now;
            }
            self.window_min_ns = self.window_min_ns.min(arrival_ns);
            let elapsed_ns = now.saturating_sub(self.previous_ns) as i64;
            let limit = elapsed_ns.saturating_mul(SLEW_NS_PER_SEC) / 1_000_000_000;
            let step = self.floor_ns.saturating_sub(self.offset_ns).clamp(-limit, limit);
            self.offset_ns = self.offset_ns.saturating_add(step);
            self.previous_ns = now;
        }
        (pts_ns.saturating_add(self.offset_ns)).max(0) as u64
    }

    fn anchor(&mut self, arrival_ns: i64, now_ns: u64) {
        self.anchored = true;
        self.offset_ns = arrival_ns;
        self.floor_ns = arrival_ns;
        self.window_min_ns = arrival_ns;
        self.window_start_ns = now_ns;
        self.previous_ns = now_ns;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_NS: u64 = 1_000_000_000 / 60;

    fn run(clock: &mut Clock, pts_us: u64, now: &mut u64) -> u64 {
        let now_ns = *now;
        clock.timestamp(pts_us, || now_ns)
    }

    #[test]
    fn the_first_frame_is_stamped_with_the_time_it_arrived() {
        let mut clock = Clock::default();
        let now = 7_000_000_000;
        assert_eq!(clock.timestamp(1_000_000, || now), now);
    }

    #[test]
    fn the_distance_between_two_frames_is_the_distance_their_timestamps_carry() {
        let mut clock = Clock::default();
        let mut now = 5_000_000_000;
        let first = run(&mut clock, 900_000, &mut now);
        now += 16_666_666;
        let second = run(&mut clock, 916_666, &mut now);
        assert_eq!(second - first, 16_666_000);
    }

    #[test]
    fn a_stall_does_not_move_the_timeline() {
        let mut clock = Clock::default();
        let mut now = 5_000_000_000;
        let first = run(&mut clock, 900_000, &mut now);
        now += 5_000_000_000;
        let second = run(&mut clock, 5_900_000, &mut now);
        assert_eq!(second - first, 5_000_000_000);
    }

    #[test]
    fn a_gap_between_the_two_streams_does_not_re_anchor() {
        let mut clock = Clock::default();
        let mut now = 5_000_000_000;
        run(&mut clock, 1_000_000, &mut now);
        now += 16_666_666;
        let video = run(&mut clock, 1_016_666, &mut now);
        now += 4_000_000;
        let audio = run(&mut clock, 1_020_000, &mut now);
        assert!(audio > video);
        assert_eq!(audio - video, 3_334_000);
    }

    #[test]
    fn the_timeline_keeps_up_with_the_host_clock() {
        let mut clock = Clock::default();
        let mut now = 1_000_000_000;
        let mut pts_us = 2_000_000;
        let drift = 1.000_1;
        let mut worst = 0i64;
        for _ in 0..60 * 60 * 10 {
            let stamp = run(&mut clock, pts_us, &mut now);
            let error = stamp as i64 - now as i64;
            if error.abs() > worst.abs() {
                worst = error;
            }
            pts_us += FRAME_NS / 1000;
            now += (FRAME_NS as f64 * drift) as u64;
        }
        assert!(worst.abs() < 5_000_000, "worst error was {worst} ns");
    }

    #[test]
    fn a_timestamp_that_cannot_be_used_falls_back_to_the_arrival_time() {
        let mut clock = Clock::default();
        let now = 9_000_000_000;
        assert_eq!(clock.timestamp(i64::MIN as u64, || now), now);
        assert_eq!(clock.timestamp(u64::MAX / 2, || now), now);
    }

    #[test]
    fn jitter_is_not_copied_into_the_timeline() {
        let mut clock = Clock::default();
        let mut now = 3_000_000_000;
        let mut pts_us = 4_000_000;
        let mut stamps = Vec::new();
        for index in 0..60 {
            let jitter = if index % 2 == 0 { 0 } else { 9_000_000 };
            now += FRAME_NS + jitter;
            stamps.push(run(&mut clock, pts_us, &mut now));
            pts_us += FRAME_NS / 1000;
        }
        for pair in stamps.windows(2) {
            let distance = pair[1] - pair[0];
            assert!(distance.abs_diff(FRAME_NS) < 200_000, "a frame moved {distance} ns");
        }
    }

    #[test]
    fn a_late_frame_at_the_window_boundary_does_not_raise_the_floor() {
        let mut clock = Clock::default();
        let mut now = 1_000_000_000;
        let mut pts_us = 2_000_000;
        let mut boundary_arrival = 0;
        for index in 0..=600 {
            // A keyframe lands on the ten second boundary and arrives late.
            let late = if index == 600 { 50_000_000 } else { 0 };
            now += FRAME_NS + late;
            if index == 600 {
                boundary_arrival = (now as i64) - (pts_us as i64) * 1000;
            }
            run(&mut clock, pts_us, &mut now);
            pts_us += FRAME_NS / 1000;
        }
        assert!(
            clock.floor_ns < boundary_arrival,
            "the floor rose to the late frame: {} against {}",
            clock.floor_ns,
            boundary_arrival
        );
    }
}
