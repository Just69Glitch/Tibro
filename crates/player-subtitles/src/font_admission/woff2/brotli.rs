//! The bounded Brotli phase is separate from SFNT reconstruction. Wuff's
//! custom callback receives exact-length decoded tables, never a partial stream.
use super::{Check, FontAdmissionError, invalid, resource};
use brotli_decompressor::{
    Allocator, BrotliDecompressStream, BrotliResult, BrotliState, SliceWrapper, SliceWrapperMut,
};
use std::{cell::Cell, mem::size_of, rc::Rc};

const CHUNK: usize = 32 * 1024;

pub(super) fn decompress(
    input: &[u8],
    expected: usize,
    workspace: usize,
    check: &mut Check<'_>,
) -> Result<Vec<u8>, FontAdmissionError> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(expected)
        .map_err(|_| resource("WOFF2 Brotli output allocation"))?;
    let budget = Rc::new(AllocationBudget {
        maximum: workspace,
        used: Cell::new(0),
        refused: Cell::new(false),
    });
    let allocator = BoundedAllocator(budget.clone());
    // BrotliState::new enables a nonstandard large-window extension.
    let mut state = BrotliState::new_strict(allocator.clone(), allocator.clone(), allocator);
    let mut scratch = [0; CHUNK];
    let mut input_offset = 0;
    let mut available_in = input.len().min(CHUNK);
    let mut total_out = 0;
    loop {
        check()?;
        // Supply one additional byte of scratch when at the expected end. An
        // overproducing stream can then be refused without growing output.
        let mut available_out = (expected - output.len() + 1).min(CHUNK);
        let mut output_offset = 0;
        let result = BrotliDecompressStream(
            &mut available_in,
            &mut input_offset,
            input,
            &mut available_out,
            &mut output_offset,
            &mut scratch,
            &mut total_out,
            &mut state,
        );
        if budget.refused.get() {
            return Err(resource("WOFF2 Brotli working allocation"));
        }
        if output_offset > expected - output.len() {
            return Err(invalid("WOFF2 Brotli produced extra table data"));
        }
        output.extend_from_slice(&scratch[..output_offset]);
        match result {
            BrotliResult::ResultSuccess => {
                check()?;
                if output.len() != expected
                    || total_out != expected
                    || input_offset != input.len()
                    || available_in != 0
                {
                    return Err(invalid("WOFF2 Brotli length or trailing data"));
                }
                return Ok(output);
            }
            BrotliResult::NeedsMoreInput if available_in == 0 && input_offset < input.len() => {
                available_in = (input.len() - input_offset).min(CHUNK);
            }
            BrotliResult::NeedsMoreOutput if output_offset != 0 => {}
            _ => return Err(invalid("malformed or truncated WOFF2 Brotli stream")),
        }
    }
}

struct AllocationBudget {
    maximum: usize,
    used: Cell<usize>,
    refused: Cell<bool>,
}

#[derive(Clone)]
struct BoundedAllocator(Rc<AllocationBudget>);

struct Memory<T> {
    values: Vec<T>,
    charge: Option<(Rc<AllocationBudget>, usize)>,
}

impl<T> Default for Memory<T> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            charge: None,
        }
    }
}

impl<T> SliceWrapper<T> for Memory<T> {
    fn slice(&self) -> &[T] {
        &self.values
    }
}

impl<T> SliceWrapperMut<T> for Memory<T> {
    fn slice_mut(&mut self) -> &mut [T] {
        &mut self.values
    }
}

impl<T> Drop for Memory<T> {
    fn drop(&mut self) {
        if let Some((budget, bytes)) = self.charge.take() {
            budget.used.set(budget.used.get() - bytes);
        }
    }
}

impl<T: Default + Clone> Allocator<T> for BoundedAllocator {
    type AllocatedMemory = Memory<T>;

    fn alloc_cell(&mut self, len: usize) -> Memory<T> {
        let budget = &self.0;
        let Some(bytes) = len.checked_mul(size_of::<T>()) else {
            budget.refused.set(true);
            return Memory::default();
        };
        if bytes > budget.maximum - budget.used.get() {
            budget.refused.set(true);
            return Memory::default();
        }
        let mut values = Vec::new();
        if values.try_reserve_exact(len).is_err() {
            budget.refused.set(true);
            return Memory::default();
        }
        values.resize(len, T::default());
        budget.used.set(budget.used.get() + bytes);
        Memory {
            values,
            charge: Some((budget.clone(), bytes)),
        }
    }

    fn free_cell(&mut self, data: Memory<T>) {
        drop(data);
    }
}
