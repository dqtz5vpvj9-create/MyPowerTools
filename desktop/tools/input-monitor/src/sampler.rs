//! Distance/time dual-threshold cursor sampler matching legacy EventSampler.

#[derive(Debug, Clone)]
pub struct EventSampler {
    pub min_distance: f64,
    pub min_interval_ns: u64,
    last_sample_x: Option<f64>,
    last_sample_y: Option<f64>,
    last_sample_ts: u64,
    last_raw_x: Option<f64>,
    last_raw_y: Option<f64>,
    pending_delta: f64,
}

impl Default for EventSampler {
    fn default() -> Self {
        Self::new(30.0, 50_000_000)
    }
}

impl EventSampler {
    pub fn new(min_distance: f64, min_interval_ns: u64) -> Self {
        Self {
            min_distance,
            min_interval_ns,
            last_sample_x: None,
            last_sample_y: None,
            last_sample_ts: 0,
            last_raw_x: None,
            last_raw_y: None,
            pending_delta: 0.0,
        }
    }

    pub fn feed(&mut self, x: f64, y: f64, timestamp_ns: u64) -> (bool, f64) {
        if let (Some(lx), Some(ly)) = (self.last_raw_x, self.last_raw_y) {
            let dx = x - lx;
            let dy = y - ly;
            self.pending_delta += (dx * dx + dy * dy).sqrt();
        }
        self.last_raw_x = Some(x);
        self.last_raw_y = Some(y);

        let (Some(sx), Some(sy)) = (self.last_sample_x, self.last_sample_y) else {
            self.last_sample_x = Some(x);
            self.last_sample_y = Some(y);
            self.last_sample_ts = timestamp_ns;
            let first = self.pending_delta;
            self.pending_delta = 0.0;
            return (true, first);
        };

        if self.pending_delta < 0.5 {
            return (false, 0.0);
        }

        let dx = x - sx;
        let dy = y - sy;
        let dist_from_sample = (dx * dx + dy * dy).sqrt();
        let elapsed = timestamp_ns.saturating_sub(self.last_sample_ts);
        if dist_from_sample >= self.min_distance || elapsed >= self.min_interval_ns {
            self.last_sample_x = Some(x);
            self.last_sample_y = Some(y);
            self.last_sample_ts = timestamp_ns;
            let delta = self.pending_delta;
            self.pending_delta = 0.0;
            return (true, delta);
        }

        (false, 0.0)
    }

    pub fn reset(&mut self) {
        self.last_sample_x = None;
        self.last_sample_y = None;
        self.last_sample_ts = 0;
        self.last_raw_x = None;
        self.last_raw_y = None;
        self.pending_delta = 0.0;
    }
}
