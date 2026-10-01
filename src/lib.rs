//! better-pulsemixer — terminal mixer for PipeWire/PulseAudio.
//!
//! Skeleton crate: the mixer itself lands on top of this once the design
//! spec (board `better_pulsemixer`) is settled.

/// Crate version, as reported by Cargo at compile time.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::version;

    #[test]
    fn version_is_not_empty() {
        assert!(!version().is_empty());
    }
}
