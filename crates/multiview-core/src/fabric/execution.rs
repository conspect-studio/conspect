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
    read: usize,
    write: usize,
    depth: NonZeroU16,
    slots: Vec<Option<T>>,
}

impl<T> History<T> {
    fn slot(&mut self, tick: u64) -> Option<&mut Option<T>> {
        let index = tick % u64::from(self.depth.get());
        // The remainder is strictly below the nonzero u16 depth.
        self.slots.get_mut(usize::try_from(index).ok()?)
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
        if PresentationWindow::new(0, cadence, 0).is_none_or(|w| w.end <= w.start) {
            return Err(CompileError::Cadence);
        }
        let order = self.order()?;
        let mut remaining = history_slots;
        for (address, inputs) in &self.0 {
            if let Producer::Delay { ticks, .. } = address.producer {
                if inputs.len() != 1 {
                    return Err(CompileError::Writer);
                }
                remaining = remaining
                    .checked_sub(usize::from(ticks.get()))
                    .ok_or(CompileError::HistoryBudget)?;
            }
        }
        let positions: BTreeMap<_, _> =
            order.iter().enumerate().map(|(i, &bus)| (bus, i)).collect();
        let mut steps = Vec::with_capacity(order.len());
        let mut history = Vec::new();
        for address in order {
            let inputs: Vec<_> = self
                .0
                .get(address)
                .ok_or(CompileError::Missing)?
                .iter()
                .map(|input| positions.get(input).copied().ok_or(CompileError::Missing))
                .collect::<Result<_, _>>()?;
            if let Producer::Delay { ticks, .. } = address.producer {
                history.push(History {
                    read: steps.len(),
                    write: *inputs.first().ok_or(CompileError::Writer)?,
                    depth: ticks,
                    slots: (0..ticks.get()).map(|_| None).collect(),
                });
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
            history,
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
        mut render: impl FnMut(&Bus, Inputs<'_, T>) -> Option<T>,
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
                        if let Some(slot) = line.slot(tick) {
                            *slot = None;
                        }
                    }
                }
            }
            if let Some(value) = self.values.get_mut(line.read) {
                *value = line.slot(window.tick).and_then(Option::take);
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
            if let Some(value) = self.values.get(line.write) {
                if let Some(slot) = line.slot(window.tick) {
                    slot.clone_from(value);
                }
            }
        }
        self.values.fill_with(|| None);
        self.last = Some(window);
        true
    }
}
