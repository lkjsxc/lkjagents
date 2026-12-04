//! One clock source for durable lifecycle timestamps and deadlines.
use chrono::Utc;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

#[derive(Clone)]
pub enum Clock {
    System,
    Manual(Arc<AtomicI64>),
}
impl Clock {
    pub fn manual(ms: i64) -> Self {
        Self::Manual(Arc::new(AtomicI64::new(ms)))
    }
    pub fn now_ms(&self) -> i64 {
        match self {
            Self::System => Utc::now().timestamp_millis(),
            Self::Manual(v) => v.load(Ordering::SeqCst),
        }
    }
    /// Fixture input; the core rejects backwards time before any adapter effect.
    pub fn advance(&self, ms: i64) -> Result<(), &'static str> {
        match self {
            Self::Manual(v) => {
                v.store(ms, Ordering::SeqCst);
                Ok(())
            }
            Self::System => Err("system_clock"),
        }
    }
}
