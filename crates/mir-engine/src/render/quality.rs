//! Optional GI budget policy for profiling. The game world never reads its output.

/// Frame-time policy that turns global illumination off under sustained overload and back on with hysteresis.
pub struct GiBudget {
    enabled: bool,
    limit_ms: f64,
    consecutive: u8,
    cooldown: u8,
    gi_extra_ms: Option<f64>,
    last_gi_ms: f64,
}

impl GiBudget {
    /// Creates a policy with GI enabled and a frame budget of `limit_ms` milliseconds.
    ///
    /// Fails unless the budget is between 0.05 and 500 ms.
    pub fn new(limit_ms: f64) -> Result<Self, String> {
        if !(0.05..=500.).contains(&limit_ms) {
            return Err("Frame budget must be between 0.05 and 500 ms".into());
        }
        Ok(Self {
            enabled: true,
            limit_ms,
            consecutive: 0,
            cooldown: 0,
            gi_extra_ms: None,
            last_gi_ms: 0.,
        })
    }

    /// Returns whether GI should be rendered for the next frame.
    pub fn gi_enabled(&self) -> bool {
        self.enabled
    }

    /// Records one frame time in milliseconds and updates the GI decision.
    ///
    /// Three consecutive frames over 105% of the budget disable GI. It returns after at
    /// least 30 frames and 12 consecutive frames whose time plus the estimated GI cost stays
    /// within 85% of the budget. Non-finite or non-positive times are ignored.
    pub fn observe(&mut self, frame_ms: f64) {
        if !frame_ms.is_finite() || frame_ms <= 0. {
            return;
        }
        if self.enabled {
            self.last_gi_ms = frame_ms;
            self.consecutive = if frame_ms > self.limit_ms * 1.05 {
                self.consecutive + 1
            } else {
                0
            };
            if self.consecutive >= 3 {
                self.enabled = false;
                self.cooldown = 30;
                self.consecutive = 0;
                self.gi_extra_ms = None;
            }
            return;
        }
        let extra = *self
            .gi_extra_ms
            .get_or_insert_with(|| (self.last_gi_ms - frame_ms).max(0.));
        self.cooldown = self.cooldown.saturating_sub(1);
        if frame_ms + extra <= self.limit_ms * 0.85 {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.consecutive = 0;
        }
        if self.cooldown == 0 && self.consecutive >= 12 {
            self.enabled = true;
            self.consecutive = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_overload_lowers_quality_and_near_boundary_does_not_oscillate() {
        let mut policy = GiBudget::new(10.).unwrap();
        for _ in 0..3 {
            policy.observe(11.);
        }
        assert!(!policy.gi_enabled());
        for _ in 0..60 {
            policy.observe(9.);
            assert!(!policy.gi_enabled());
        }
        for _ in 0..12 {
            policy.observe(5.);
        }
        assert!(policy.gi_enabled());
        for _ in 0..4 {
            policy.observe(9.4);
            policy.observe(10.4);
            assert!(policy.gi_enabled());
        }
    }
}
