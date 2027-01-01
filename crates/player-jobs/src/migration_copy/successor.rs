//! Exact successor validation before publishing an initialized destination.
use super::*;

impl Background {
    pub fn start_verified_migration(
        options: CacheOptions,
        limits: Limits,
        proof: VerifiedMigrationCopy,
    ) -> Result<Self, StartError> {
        if !proof.authority.load(Ordering::Acquire) {
            return Err(StartError::Invalid(
                player_core::jobs::AdmissionError::StaleEpoch,
            ));
        }
        if proof
            .source_owner
            .upgrade()
            .is_some_and(|owner| owner.lock().status.state != crate::ServiceState::Exited)
        {
            return Err(StartError::Invalid(player_core::jobs::AdmissionError::Busy));
        }
        Self::start_with_verification(
            options,
            limits,
            Cache::open,
            Some(proof.destination().clone()),
            Some(proof),
        )
    }
}

pub(crate) fn verify_successor(
    cache: &mut Cache,
    proof: &VerifiedMigrationCopy,
    shared: &Shared,
) -> Result<(), &'static str> {
    if !proof.authority.load(Ordering::Acquire)
        || cache.root_attestation().as_ref().ok() != Some(&proof.destination)
        || cache.epoch() != proof.destination_epoch
        || proof.products.len() > player_cache::MAX_ENTRIES
    {
        return Err("migration successor root or epoch changed");
    }
    let mut buffer = [0_u8; 65_536];
    for product in &proof.products {
        if shared.lock().closing() {
            return Err("migration successor verification cancelled");
        }
        let mut lease = cache
            .acquire_exact_preserving(
                &product.key,
                product.destination_id,
                proof.destination_epoch,
            )
            .map_err(|_| "migration successor product unavailable")?
            .ok_or("migration successor product identity changed")?;
        if lease.len() != product.length {
            return Err("migration successor product length changed");
        }
        let mut digest = Sha256::new();
        let mut remaining = product.length;
        while remaining != 0 {
            if shared.lock().closing() {
                return Err("migration successor verification cancelled");
            }
            let amount = remaining.min(buffer.len() as u64) as usize;
            lease
                .read_exact(&mut buffer[..amount])
                .map_err(|_| "migration successor product read failed")?;
            digest.update(&buffer[..amount]);
            remaining -= amount as u64;
        }
        let actual: [u8; 32] = digest.finalize().into();
        if actual != product.sha256 {
            return Err("migration successor product bytes changed");
        }
        // Each lease closes before the next product, preserving the cache's
        // existing bounded reader limit even for the maximum-size manifest.
    }
    Ok(())
}
