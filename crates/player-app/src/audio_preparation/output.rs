use super::{JobFailure, MAX_STEP_WRITE_BYTES, budget};

/// Serialized Matroska bytes ready for the existing protected artifact writer.
#[derive(Default)]
pub(super) struct SerializedOutput {
    // Includes any validated bytes still waiting in the tail.
    accepted: u64,
    tail: Vec<u8>,
}

impl SerializedOutput {
    pub(super) fn is_empty(&self) -> bool {
        self.accepted == 0
    }

    pub(super) fn append(
        &mut self,
        bytes: &[u8],
        artifact_limit: u64,
        write: impl FnOnce(&[u8]) -> Result<(), JobFailure>,
    ) -> Result<(), JobFailure> {
        if bytes.is_empty() {
            return Ok(());
        }
        let next = self
            .accepted
            .checked_add(bytes.len() as u64)
            .filter(|&total| total <= artifact_limit && bytes.len() <= MAX_STEP_WRITE_BYTES)
            .ok_or_else(|| budget("declared artifact or step write bound exceeded"))?;

        if self.tail.is_empty() && bytes.len() == MAX_STEP_WRITE_BYTES {
            write(bytes)?;
        } else {
            if self.tail.capacity() == 0 {
                self.tail
                    .try_reserve_exact(MAX_STEP_WRITE_BYTES)
                    .map_err(|_| budget("audio copy output buffer allocation failed"))?;
            }
            let previous = self.tail.len();
            let room = MAX_STEP_WRITE_BYTES - previous;
            let (prefix, remainder) = bytes.split_at(room.min(bytes.len()));
            self.tail.extend_from_slice(prefix);
            if self.tail.len() == MAX_STEP_WRITE_BYTES {
                if let Err(error) = write(&self.tail) {
                    self.tail.truncate(previous);
                    return Err(error);
                }
                self.tail.clear();
                self.tail.extend_from_slice(remainder);
            }
        }
        self.accepted = next;
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        write: impl FnOnce(&[u8]) -> Result<(), JobFailure>,
    ) -> Result<(), JobFailure> {
        if !self.tail.is_empty() {
            write(&self.tail)?;
            self.tail.clear();
        }
        Ok(())
    }
}
