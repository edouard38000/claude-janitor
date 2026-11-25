//! Clock seam, so tests control "now" (file ages, Run timestamps).

use std::time::SystemTime;

pub trait Clock {
    fn now(&self) -> SystemTime;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}
