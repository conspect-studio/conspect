//! Single-owner, indexed media execution. Graph lookups and storage allocation
//! belong to compilation; a tick never waits for an input to become available.

use super::{Bus, Graph, GraphError, Producer};
use crate::{presentation::PresentationWindow, time::Rational};
use std::collections::BTreeMap;
use std::num::NonZeroU16;

/// Refusal before a revision can become active.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CompileError {
    /// An invalid instantaneous dependency.
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// Only one resolved signal may write a delay line.
    #[error("history requires exactly one writer")]
    Writer,
    /// Aggregate committed signal slots exceed the caller's reservation.
    #[error("insufficient committed history slots")]
    HistoryBudget,
    /// A writer has no known payload bound, or the reservation cannot fit.
    #[error("unknown or insufficient history payload capacity")]
    HistoryBytes,
    /// Invalid or unrepresentable output interval.
    #[error("invalid presentation cadence")]
    Cadence,
    /// A dependency is missing from the compiled order.
    #[error("missing resolved bus")]
    Missing,
}

struct Step {
    address: Bus,
    inputs: Vec<usize>,
}

struct History<T> {
    reads: Vec<(usize, NonZeroU16)>,
    write: usize,
    depth: NonZeroU16,
    slots: Vec<Option<T>>,
}

impl<T> History<T> {
    fn index(&self, tick: u64) -> Option<usize> {
        let index = tick % u64::from(self.depth.get());
        // The remainder is strictly below the nonzero u16 depth.
        usize::try_from(index).ok()
    }
}

/// Immutable revision with tick-local scratch and private history. Use cheap,
/// immutable shared handles as `T`; never retain a scarce decoder ring in lieu
/// of reserving separate history storage. Recompile when a binding changes.
pub struct Execution<T> {
    cadence: Rational,
    steps: Vec<Step>,
    values: Vec<Option<T>>,
    history: Vec<History<T>>,
    last: Option<PresentationWindow>,
}

/// Borrowed view restricted to the declared dependencies of the current step.
pub struct Inputs<'a, T> {
    steps: &'a [Step],
    indices: &'a [usize],
    values: &'a [Option<T>],
}

impl<'a, T> Inputs<'a, T> {
    /// Selected signal, or no media for an unbound, missing or cold input.
    #[must_use]
    pub fn get(&self, address: &Bus) -> Option<&'a T> {
        self.iter().find(|(bus, _)| *bus == address)?.1
    }

    /// Every declared input, including gaps, in canonical address order.
    pub fn iter(&self) -> impl Iterator<Item = (&'a Bus, Option<&'a T>)> + '_ {
        self.indices
            .iter()
            .filter_map(|&i| Some((&self.steps.get(i)?.address, self.values.get(i)?.as_ref())))
    }
}

impl Graph {
    /// Longest retained offset per exact writer, in ticks. Parallel reads
    /// share history, but a chained store writes its own (possibly cold) input.
    ///
    /// # Errors
    /// Each delay must have exactly one writer.
    pub fn history_depths(&self) -> Result<BTreeMap<&Bus, NonZeroU16>, CompileError> {
        let mut depths = BTreeMap::<&Bus, NonZeroU16>::new();
        for (address, inputs) in &self.0 {
            if let Producer::Delay { ticks, .. } = address.producer {
                if inputs.len() != 1 {
                    return Err(CompileError::Writer);
                }
                let writer = inputs.first().ok_or(CompileError::Writer)?;
                depths
                    .entry(writer)
                    .and_modify(|depth| *depth = (*depth).max(ticks))
                    .or_insert(ticks);
            }
        }
        Ok(depths)
    }

    /// Compile a trusted, already authorized demand closure off the clock.
    /// `history_slots` is the aggregate reservation in signal handles, not a
    /// byte estimate; the caller must separately admit payload storage.
    ///
    /// # Errors
    /// Rejects cycles, malformed history writers, invalid cadence or an
    /// insufficient history budget before allocating any history ring.
    pub fn compile<T>(
        &self,
        cadence: Rational,
        history_slots: usize,
    ) -> Result<Execution<T>, CompileError> {
        self.compile_reserved(cadence, history_slots, 0, |_| Some(0))
    }

    /// Admit payload capacity before allocating rings. Supply an upper bound
    /// per committed sample for each writer, including any surface padding.
    /// The caller owns the actual storage and any additional live/sink slots.
    ///
    /// # Errors
    /// As [`Self::compile`], plus unknown, overflowing or over-budget payloads.
    pub fn compile_reserved<T>(
        &self,
        cadence: Rational,
        history_slots: usize,
        history_bytes: usize,
        mut sample_bytes: impl FnMut(&Bus) -> Option<usize>,
    ) -> Result<Execution<T>, CompileError> {
        if PresentationWindow::new(0, cadence, 0).is_none_or(|w| w.end <= w.start) {
            return Err(CompileError::Cadence);
        }
        let order = self.order()?;
        let mut remaining = history_slots;
        let mut bytes = history_bytes;
        let depths = self.history_depths()?;
        for (&writer, depth) in &depths {
            let count = usize::from(depth.get());
            remaining = remaining
                .checked_sub(count)
                .ok_or(CompileError::HistoryBudget)?;
            bytes = sample_bytes(writer)
                .and_then(|n| n.checked_mul(count))
                .and_then(|n| bytes.checked_sub(n))
                .ok_or(CompileError::HistoryBytes)?;
        }
        let positions: BTreeMap<_, _> =
            order.iter().enumerate().map(|(i, &bus)| (bus, i)).collect();
        let mut steps = Vec::with_capacity(order.len());
        let mut history = BTreeMap::new();
        for (writer, depth) in depths {
            let write = *positions.get(writer).ok_or(CompileError::Missing)?;
            history.insert(
                write,
                History {
                    reads: Vec::new(),
                    write,
                    depth,
                    slots: (0..depth.get()).map(|_| None).collect(),
                },
            );
        }
        for address in order {
            let inputs: Vec<_> = self
                .0
                .get(address)
                .ok_or(CompileError::Missing)?
                .iter()
                .map(|input| positions.get(input).copied().ok_or(CompileError::Missing))
                .collect::<Result<_, _>>()?;
            if let Producer::Delay { ticks, .. } = address.producer {
                let writer = inputs.first().ok_or(CompileError::Writer)?;
                history
                    .get_mut(writer)
                    .ok_or(CompileError::Missing)?
                    .reads
                    .push((steps.len(), ticks));
            }
            steps.push(Step {
                address: address.clone(),
                inputs,
            });
        }
        Ok(Execution {
            cadence,
            values: (0..steps.len()).map(|_| None).collect(),
            steps,
            history: history.into_values().collect(),
            last: None,
        })
    }
}

impl<T: Clone> Execution<T> {
    /// Execute each ordinary bus once. All delays read before any writer
    /// commits. A cold or skipped write yields `None` (render slate/silence).
    /// The callback must not block, including when publishing to a slow sink.
    /// Returns false without touching state for a late, repeated or foreign tick.
    pub fn tick(
        &mut self,
        window: PresentationWindow,
        render: impl FnMut(&Bus, Inputs<'_, T>) -> Option<T>,
    ) -> bool {
        self.tick_with_store(window, render, |_, value| Some(value.clone()))
    }

    /// As [`Self::tick`], but prepare a retained sample once per nonempty
    /// writer after rendering. Use this to copy scarce decoder surfaces into
    /// a separately reserved pool. Return `None` on exhaustion, never wait.
    pub fn tick_with_store(
        &mut self,
        window: PresentationWindow,
        mut render: impl FnMut(&Bus, Inputs<'_, T>) -> Option<T>,
        mut store: impl FnMut(&Bus, &T) -> Option<T>,
    ) -> bool {
        if self
            .last
            .is_some_and(|last| window.tick <= last.tick || window.generation < last.generation)
            || window.end <= window.start
            || PresentationWindow::new(window.tick, self.cadence, window.generation) != Some(window)
        {
            return false;
        }
        for line in &mut self.history {
            if let Some(last) = self.last {
                let gap = window.tick - last.tick - 1;
                if last.generation != window.generation || gap >= u64::from(line.depth.get()) {
                    line.slots.fill_with(|| None);
                } else {
                    // Overwrite only skipped positions, never iterate an
                    // unbounded tick gap or replay stale pixels on wrap.
                    for tick in last.tick + 1..window.tick {
                        if let Some(slot) = line.index(tick).and_then(|i| line.slots.get_mut(i)) {
                            *slot = None;
                        }
                    }
                }
            }
            for &(read, offset) in &line.reads {
                if let Some(value) = self.values.get_mut(read) {
                    *value = window
                        .tick
                        .checked_sub(u64::from(offset.get()))
                        .and_then(|tick| line.index(tick))
                        .and_then(|i| line.slots.get(i))
                        .cloned()
                        .flatten();
                }
            }
        }
        for (i, step) in self.steps.iter().enumerate() {
            if !matches!(step.address.producer, Producer::Delay { .. }) {
                let signal = render(
                    &step.address,
                    Inputs {
                        steps: &self.steps,
                        indices: &step.inputs,
                        values: &self.values,
                    },
                );
                if let Some(value) = self.values.get_mut(i) {
                    *value = signal;
                }
            }
        }
        for line in &mut self.history {
            if let Some(slot) = line.index(window.tick).and_then(|i| line.slots.get_mut(i)) {
                *slot = self
                    .values
                    .get(line.write)
                    .and_then(Option::as_ref)
                    .zip(self.steps.get(line.write))
                    .and_then(|(value, step)| store(&step.address, value));
            }
        }
        self.values.fill_with(|| None);
        self.last = Some(window);
        true
    }
}
