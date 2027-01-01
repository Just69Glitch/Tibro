use crate::*;
/// Controlled infrastructure producer; no decoding or detached work.
pub struct PatternFactory {
    byte: u8,
    length: u64,
}
impl PatternFactory {
    pub fn new(byte: u8, length: u64) -> Self {
        Self { byte, length }
    }
}
impl ProducerFactory for PatternFactory {
    fn create(&mut self, _: u8) -> Result<Box<dyn Producer>, JobFailure> {
        Ok(Box::new(Pattern {
            buffer: None,
            byte: self.byte,
            length: self.length,
            done: 0,
        }))
    }
}
struct Pattern {
    buffer: Option<Box<[u8; MAX_STEP_WRITE_BYTES]>>,
    byte: u8,
    length: u64,
    done: u64,
}
impl Producer for Pattern {
    fn step(&mut self, context: &mut JobContext<'_>) -> StepOutcome {
        if context.working_maximum < MAX_STEP_WRITE_BYTES as u64 {
            return StepOutcome::Fail(failure(
                FailureClass::ResourceLimit,
                "pattern requires a 64 KiB working reservation",
            ));
        }
        if self.length > context.maximum {
            return StepOutcome::Fail(failure(
                FailureClass::ResourceLimit,
                "pattern exceeds declared temporary reservation",
            ));
        }
        if let Err(error) = context.checkpoint() {
            return StepOutcome::Fail(error);
        }
        let count = (self.length - self.done).min(MAX_STEP_WRITE_BYTES as u64) as usize;
        let buffer = self
            .buffer
            .get_or_insert_with(|| Box::new([self.byte; MAX_STEP_WRITE_BYTES]));
        if let Err(error) = context.write(&buffer[..count]) {
            return StepOutcome::Fail(error);
        }
        self.done += count as u64;
        if self.done == self.length {
            StepOutcome::Complete
        } else {
            match context.progress(Progress::Units {
                done: self.done,
                total: self.length,
            }) {
                Ok(()) => StepOutcome::Yield,
                Err(error) => StepOutcome::Fail(error),
            }
        }
    }
}
