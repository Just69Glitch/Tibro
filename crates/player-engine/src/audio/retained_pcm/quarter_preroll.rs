// The real playing terminal depends on original PCM from the other tee branch.
// Only the private unclocked monitor may collect samples during a slow preroll.
pub(super) struct DryPreroll<'a> {
    port: &'a RetainedPcmPort,
    locked: bool,
}

impl RetainedPcmPort {
    pub(super) fn begin_slow_preroll(
        &self,
        rate: f64,
    ) -> Result<Option<DryPreroll<'_>>, SessionError> {
        if !(0.1..1.0).contains(&rate) {
            return Ok(None);
        }
        if self.dry.current_state() != gst::State::Paused
            || self.dry.is_locked_state()
            || self.dry.property::<bool>("sync")
            || self.dry.property::<bool>("async")
            || !self.dry.set_locked_state(true)
        {
            return Err(native(
                "private dry monitor is not available for paused source preroll",
            ));
        }
        let guard = DryPreroll {
            port: self,
            locked: true,
        };
        self.dry.set_state(gst::State::Playing).map_err(native)?;
        Ok(Some(guard))
    }
}

impl DryPreroll<'_> {
    pub(super) fn restore(mut self) -> Result<(), SessionError> {
        self.unlock()?;
        if self.port.dry.current_state() != gst::State::Paused {
            return Err(native(
                "private dry monitor did not return to its paused parent",
            ));
        }
        Ok(())
    }

    fn unlock(&mut self) -> Result<(), SessionError> {
        if self.locked {
            if !self.port.dry.set_locked_state(false) {
                return Err(native(
                    "private dry monitor state ownership changed during preroll",
                ));
            }
            self.locked = false;
            self.port.dry.sync_state_with_parent().map_err(native)?;
        }
        Ok(())
    }
}

impl Drop for DryPreroll<'_> {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}
