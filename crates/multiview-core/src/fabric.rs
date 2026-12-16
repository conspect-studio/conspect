//! Typed logical media addresses and control-plane dependency compiler.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

mod execution;
pub use execution::{CompileError, Execution, Inputs};

/// Broad routing class. The track carries the stable stream identifier, not its demux index.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Plane {
    /// Moving or still pictures.
    Video,
    /// A sound programme or discrete track.
    Audio,
    /// Caption or subtitle cues.
    Subtitle,
    /// Discrete timed messages, including splice cues.
    Event,
    /// Associated timed data, including KLV.
    Metadata,
    /// Timecode values, not a clock authority.
    Timecode,
}

/// The requested signal, independent of its physical device or representation owner.
#[derive(Debug, Clone, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Tap {
    /// Resolve to the cheapest equivalent that meets the consumer's contract.
    #[default]
    Auto,
    /// Original incoming packets.
    Original,
    /// Formatted signal before encoding.
    Formatted,
    /// Actual compressed bitstream.
    Encoded,
    /// Explicit representation selected from the producer inventory.
    Derived {
        /// Stable representation key, scoped to this producer and track.
        key: String,
    },
}

/// Producer identity. A cell is scoped by its instance, never its template.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Producer {
    /// Live input, generator or VT channel.
    Source {
        /// Source registry key.
        id: String,
    },
    /// Output service.
    Output {
        /// Output registry key.
        id: String,
    },
    /// Rendered layout instance.
    Layout {
        /// Instance key.
        id: String,
    },
    /// Input to an individual cell before placement.
    Cell {
        /// Instance key.
        layout: String,
        /// Cell key.
        cell: String,
    },
    /// Program, Preview or Clean.
    Mixer {
        /// Mixer bus key.
        id: String,
    },
    /// A registered history producer. Only trusted graph construction may introduce this node.
    Delay {
        /// Frame-store key.
        id: String,
        /// Committed ticks of history.
        #[cfg_attr(feature = "openapi", schema(value_type = u16, minimum = 1))]
        ticks: NonZeroU16,
    },
}

/// Wire address. Physical placement and transient frame generations never affect this key.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Bus {
    /// Origin namespace; `local` is relative to this engine.
    pub node: String,
    /// Signal owner.
    pub producer: Producer,
    /// Stream family.
    pub plane: Plane,
    /// None selects the default track of this family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    /// Stage of this track.
    #[serde(default)]
    pub tap: Tap,
}

impl Bus {
    /// Automatic local selection.
    #[must_use]
    pub fn local(producer: Producer, plane: Plane) -> Self {
        Self {
            node: "local".into(),
            producer,
            plane,
            track: None,
            tap: Tap::Auto,
        }
    }
}

/// Validation failures before graph publication.
#[derive(Debug, Clone, Copy, Eq, PartialEq, thiserror::Error)]
pub enum GraphError {
    /// No implicit conversion between media classes.
    #[error("incompatible media planes")]
    Plane,
    /// An instantaneous path reaches itself.
    #[error("feedback requires an explicit delay on every cycle")]
    Feedback,
}

/// Control-plane dependency graph of resolved, authorized taps. Not a frame cache.
#[derive(Debug, Default)]
pub struct Graph(BTreeMap<Bus, BTreeSet<Bus>>);

impl Graph {
    /// Add a dependency once, even when a consumer uses the same signal repeatedly.
    ///
    /// # Errors
    /// Returns [`GraphError::Plane`] without mutation for incompatible media.
    pub fn connect(&mut self, consumer: &Bus, input: &Bus) -> Result<(), GraphError> {
        if consumer.plane != input.plane {
            return Err(GraphError::Plane);
        }
        self.0.entry(input.clone()).or_default();
        self.0
            .entry(consumer.clone())
            .or_default()
            .insert(input.clone());
        Ok(())
    }

    /// Inputs before consumers. History reads have no current-tick dependencies;
    /// their writers run after this pass. Iterative to avoid input-dependent stack depth.
    ///
    /// # Errors
    /// Returns [`GraphError::Feedback`] if any cycle lacks a history boundary.
    pub fn order(&self) -> Result<Vec<&Bus>, GraphError> {
        let mut users = BTreeMap::<&Bus, Vec<&Bus>>::new();
        let mut pending = BTreeMap::new();
        let mut ready = BTreeSet::new();
        for (bus, inputs) in &self.0 {
            if inputs.is_empty() || matches!(bus.producer, Producer::Delay { .. }) {
                ready.insert(bus);
            } else {
                pending.insert(bus, inputs.len());
                for input in inputs {
                    users.entry(input).or_default().push(bus);
                }
            }
        }
        let mut result = Vec::with_capacity(self.0.len());
        while let Some(bus) = ready.pop_first() {
            result.push(bus);
            for user in users.remove(bus).unwrap_or_default() {
                if let Some(count) = pending.get_mut(user) {
                    *count -= 1;
                    if *count == 0 {
                        ready.insert(user);
                    }
                }
            }
        }
        if result.len() == self.0.len() {
            Ok(result)
        } else {
            Err(GraphError::Feedback)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tap(id: &str) -> Bus {
        Bus::local(Producer::Layout { id: id.into() }, Plane::Video)
    }

    #[test]
    fn bounded_history_reads_exact_commits_and_fences_discontinuities() {
        let output = tap("wall");
        let delay = Bus::local(
            Producer::Delay {
                id: "history".into(),
                ticks: 2.try_into().unwrap(),
            },
            Plane::Video,
        );
        let mut graph = Graph::default();
        graph.connect(&output, &delay).unwrap();
        graph.connect(&delay, &output).unwrap();
        let cadence = crate::time::Rational::new(30000, 1001);
        assert!(matches!(
            graph.compile::<u64>(cadence, 1),
            Err(CompileError::HistoryBudget)
        ));
        let mut run = graph.compile::<u64>(cadence, 2).unwrap();
        let mut sample = |tick, generation, expected: Option<u64>| {
            let mut called = false;
            let window =
                crate::presentation::PresentationWindow::new(tick, cadence, generation).unwrap();
            let accepted = run.tick(window, |address, inputs| {
                assert_eq!(address, &output);
                assert!(!called);
                called = true;
                assert_eq!(inputs.get(&delay).copied(), expected);
                Some(tick)
            });
            assert_eq!(called, accepted);
            accepted
        };
        assert!(sample(0, 0, None));
        assert!(sample(1, 0, None));
        assert!(sample(2, 0, Some(0)));
        assert!(!sample(2, 1, None));
        assert!(sample(4, 0, Some(2)));
        assert!(sample(5, 0, None)); // missing 3, not the old 1
        assert!(sample(6, 1, None));
        assert!(!sample(7, 0, None));
        assert!(sample(7, 1, None));
        assert!(sample(8, 1, Some(6)));
    }

    #[test]
    fn history_requires_a_single_writer_and_cycles_still_fail_compilation() {
        let (a, b) = (tap("a"), tap("b"));
        let delay = Bus::local(
            Producer::Delay {
                id: "store".into(),
                ticks: 1.try_into().unwrap(),
            },
            Plane::Video,
        );
        let mut graph = Graph::default();
        let cadence = crate::time::Rational::new(25, 1);
        graph.connect(&a, &delay).unwrap();
        assert!(matches!(
            graph.compile::<u8>(cadence, 4),
            Err(CompileError::Writer)
        ));
        graph.connect(&delay, &a).unwrap();
        graph.connect(&a, &b).unwrap();
        graph.connect(&b, &a).unwrap();
        assert!(matches!(
            graph.compile::<u8>(cadence, 4),
            Err(CompileError::Graph(GraphError::Feedback))
        ));
        let mut ambiguous = Graph::default();
        ambiguous.connect(&delay, &a).unwrap();
        ambiguous.connect(&delay, &b).unwrap();
        assert!(matches!(
            ambiguous.compile::<u8>(cadence, 4),
            Err(CompileError::Writer)
        ));
    }

    #[test]
    fn payload_admission_and_store_failures_are_per_exact_writer() {
        use std::sync::Arc;
        let cadence = crate::time::Rational::new(25, 1);
        let raw = tap("input");
        let mut fit = raw.clone();
        fit.tap = Tap::Derived { key: "fit".into() };
        let mut graph = Graph::default();
        let wall = tap("wall");
        for (name, writer, depth) in [("a", &raw, 2_u16), ("b", &raw, 1), ("c", &fit, 1)] {
            let bus = Bus::local(
                Producer::Delay {
                    id: name.into(),
                    ticks: depth.try_into().unwrap(),
                },
                Plane::Video,
            );
            graph.connect(&bus, writer).unwrap();
            graph.connect(&wall, &bus).unwrap();
        }
        let bytes = |bus: &Bus| Some(if bus == &raw { 12 } else { 6 });
        for refused in [
            graph.compile_reserved::<u8>(cadence, 3, 29, bytes),
            graph.compile_reserved(cadence, 3, usize::MAX, |_| Some(usize::MAX)),
            graph.compile_reserved(cadence, 3, usize::MAX, |_| None),
        ] {
            assert!(matches!(refused, Err(CompileError::HistoryBytes)));
        }
        let mut run = graph
            .compile_reserved::<Arc<u64>>(cadence, 3, 30, bytes)
            .unwrap();
        let mut stored = 0;
        for tick in 0..10 {
            let sample = Arc::new(tick);
            let window = crate::presentation::PresentationWindow::new(tick, cadence, 0).unwrap();
            assert!(run.tick_with_store(
                window,
                |bus, inputs| {
                    if bus != &wall {
                        return Some(sample.clone());
                    }
                    let mut taps = 0;
                    for (delay, signal) in inputs.iter() {
                        let Producer::Delay { id, ticks } = &delay.producer else {
                            continue;
                        };
                        taps += 1;
                        let expected = tick
                            .checked_sub(u64::from(ticks.get()))
                            .filter(|t| *t != 3 || id == "c");
                        assert_eq!(signal.map(|v| **v), expected);
                    }
                    assert_eq!(taps, 3);
                    None
                },
                |writer, value| {
                    stored += 1;
                    // A failed raw commit must not repeat an old frame on wrap
                    // or affect the already converted representation.
                    (tick != 3 || writer == &fit).then(|| Arc::new(**value))
                }
            ));
            assert_eq!(Arc::strong_count(&sample), 1);
        }
        assert_eq!(stored, 20);
    }

    #[test]
    fn parallel_delay_taps_share_one_writer_ring_at_absolute_tick_offsets() {
        use std::sync::Arc;
        let cadence = crate::time::Rational::new(30000, 1001);
        let wall = tap("wall");
        let mut graph = Graph::default();
        let taps = [1_u16, 3, 3, 7]
            .into_iter()
            .enumerate()
            .map(|(i, depth)| {
                let delay = Bus::local(
                    Producer::Delay {
                        id: format!("frame-store-{i}"),
                        ticks: depth.try_into().unwrap(),
                    },
                    Plane::Video,
                );
                graph.connect(&delay, &wall).unwrap();
                graph.connect(&wall, &delay).unwrap();
                (delay, u64::from(depth))
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            graph.compile::<Arc<u64>>(cadence, 6),
            Err(CompileError::HistoryBudget)
        ));
        let mut run = graph.compile::<Arc<u64>>(cadence, 7).unwrap();
        for tick in 0..20_000_u64 {
            if tick % 29 < 2 {
                continue;
            }
            let window =
                crate::presentation::PresentationWindow::new(tick, cadence, tick / 151).unwrap();
            let frame = Arc::new(tick);
            assert!(run.tick(window, |bus, inputs| {
                assert_eq!(bus, &wall);
                for (delay, depth) in &taps {
                    let expected = tick
                        .checked_sub(*depth)
                        .filter(|t| t / 151 == tick / 151 && t % 29 >= 2 && t % 11 != 0);
                    assert_eq!(inputs.get(delay).map(|v| **v), expected);
                }
                (tick % 11 != 0).then(|| Arc::clone(&frame))
            }));
            assert_eq!(Arc::strong_count(&frame), 1 + usize::from(tick % 11 != 0));
        }
    }

    #[test]
    fn shared_inputs_and_chained_delays_survive_gaps_without_retaining_scratch() {
        use std::sync::Arc;
        let cadence = crate::time::Rational::new(60000, 1001);
        let source = tap("source");
        let delay = |name: &str| {
            Bus::local(
                Producer::Delay {
                    id: name.into(),
                    ticks: 1.try_into().unwrap(),
                },
                Plane::Video,
            )
        };
        let (first, second) = (delay("z"), delay("a"));
        let mut graph = Graph::default();
        graph.connect(&first, &source).unwrap();
        graph.connect(&second, &first).unwrap();
        for sink in [tap("left"), tap("right")] {
            graph.connect(&sink, &second).unwrap();
            graph.connect(&sink, &source).unwrap();
        }
        assert!(matches!(
            graph.compile::<Arc<u64>>(cadence, 1),
            Err(CompileError::HistoryBudget)
        ));
        let mut run = graph.compile::<Arc<u64>>(cadence, 2).unwrap();
        let mut held = None;
        for tick in 0..50_000_u64 {
            if tick % 17 == 0 {
                continue;
            }
            let window =
                crate::presentation::PresentationWindow::new(tick, cadence, tick / 101).unwrap();
            let frame = Arc::new(tick);
            let mut calls = 0;
            assert!(run.tick(window, |bus, inputs| {
                calls += 1;
                if bus == &source {
                    return Some(Arc::clone(&frame));
                }
                assert!(Arc::ptr_eq(inputs.get(&source).unwrap(), &frame));
                let expected = tick
                    .checked_sub(2)
                    .filter(|&t| t / 101 == tick / 101 && t % 17 != 0 && (t + 1) % 17 != 0);
                assert_eq!(inputs.get(&second).map(|v| **v), expected);
                if tick == 1 {
                    held = Some(Arc::clone(&frame));
                }
                Some(Arc::clone(&frame))
            }));
            assert_eq!(calls, 3);
            assert_eq!(Arc::strong_count(&frame), 2 + usize::from(tick == 1));
        }
        assert_eq!(Arc::strong_count(&held.unwrap()), 1);
    }

    #[test]
    fn feedback_needs_real_history_on_every_cycle() {
        let (a, b, c) = (tap("a"), tap("b"), tap("c"));
        let mut g = Graph::default();
        g.connect(&a, &b).unwrap();
        g.connect(&b, &c).unwrap();
        let delay = Bus::local(
            Producer::Delay {
                id: "d".into(),
                ticks: 1.try_into().unwrap(),
            },
            Plane::Video,
        );
        g.connect(&c, &delay).unwrap();
        g.connect(&delay, &a).unwrap();
        let order = g.order().unwrap();
        assert_eq!(order, [&delay, &c, &b, &a]);
        g.connect(&c, &b).unwrap();
        assert_eq!(g.order(), Err(GraphError::Feedback));
    }

    #[test]
    fn scope_track_and_plane_are_part_of_identity() {
        let a = tap("a");
        let mut b = a.clone();
        b.node = "remote".into();
        let mut g = Graph::default();
        g.connect(&a, &b).unwrap();
        g.connect(&a, &b).unwrap();
        b.track = Some("v2".into());
        g.connect(&a, &b).unwrap();
        b.plane = Plane::Audio;
        assert_eq!(g.connect(&a, &b), Err(GraphError::Plane));
        assert_eq!(g.order().unwrap().len(), 3);
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<Bus>(&json).unwrap(), b);
    }
}
