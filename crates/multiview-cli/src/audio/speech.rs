//! On-demand, pre-mix speech tap. No decoder, queue, lock or tick callback.

use std::sync::Arc;

use multiview_audio::store::AudioStore;
use multiview_control::speech::{SpeechAudio, SpeechChunk};
use multiview_framestore::SwapCell;

use super::{canonical_format, AudioControlHandle};

struct SourceAudio(Arc<SwapCell<Option<Arc<AudioControlHandle>>>>);

/// Read only the requested source's decoded 48 kHz stereo store. The caller
/// holds the source demand lease and remembers its previous exclusive end:
/// repeated polls of a stopped decoder must never advance the transcript.
#[must_use]
pub fn speech_audio(slot: Arc<SwapCell<Option<Arc<AudioControlHandle>>>>) -> Arc<dyn SpeechAudio> {
    Arc::new(SourceAudio(slot))
}

impl SpeechAudio for SourceAudio {
    fn latest(&self, source: &str) -> Option<SpeechChunk> {
        let route = self.0.load()?;
        let store = route.sources.load().get(source).cloned()?;
        let chunk = sample(&store)?;
        // A source may have been removed or replaced during the copy. Do not
        // advertise an old store's content as belonging to its replacement.
        let current = self.0.load()?;
        let sources = current.sources.load();
        Arc::ptr_eq(&store, sources.get(source)?).then_some(chunk)
    }
}

// 31-tap symmetric Hamming-windowed sinc at 6.96 kHz (0.145 cycles per
// input frame), normalised for unity DC gain. Decimating without a low-pass
// filter folds the 8–24 kHz band into the recogniser's speech band.
const FILTER: [f32; 31] = [
    0.001_511_968,
    0.000_383_490_9,
    -0.001_938_522,
    -0.004_441_717,
    -0.003_775_14,
    0.003_047_944,
    0.013_233_56,
    0.016_518_7,
    0.002_515_542,
    -0.026_369_33,
    -0.048_395_35,
    -0.032_487_89,
    0.038_420_16,
    0.147_960_4,
    0.248_878_6,
    0.289_875,
    0.248_878_6,
    0.147_960_4,
    0.038_420_16,
    -0.032_487_89,
    -0.048_395_35,
    -0.026_369_33,
    0.002_515_542,
    0.016_518_7,
    0.013_233_56,
    0.003_047_944,
    -0.003_775_14,
    -0.004_441_717,
    -0.001_938_522,
    0.000_383_490_9,
    0.001_511_968,
];

#[allow(clippy::cast_possible_truncation, clippy::as_conversions)] // rounded and saturated PCM16
fn sample(store: &AudioStore) -> Option<SpeechChunk> {
    if store.format() != canonical_format() {
        return None;
    }
    // Keep rounding holes of at most 1 ms, never bridge a discontinuity.
    // Live stores retain 30 s; file/audio-only rings can give us at most 2 s.
    let (end, stereo) = store.latest_pcm(4 * 48_000 + FILTER.len() - 1, 48)?;
    // Phase-lock every poll to frame zero. Trim 0..2 trailing input frames;
    // the same output sample has the same FIR history across overlapping polls.
    let end = u64::try_from(end).ok()?;
    let frames = (stereo.len() / 2).checked_sub(usize::try_from(end % 3).ok()?)?;
    let count = frames.checked_sub(FILTER.len() - 1)? / 3;
    if count == 0 {
        return None;
    }
    let start = frames - count * 3 - (FILTER.len() - 1);
    let mono: Vec<_> = stereo
        .get(2 * start..2 * frames)?
        .chunks_exact(2)
        .map(|pair| pair.iter().sum::<f32>() * 0.5)
        .collect();
    let pcm = mono
        .get(2..)?
        .windows(FILTER.len())
        .step_by(3)
        .map(|window| {
            let value: f32 = window.iter().zip(FILTER).map(|(x, h)| x * h).sum();
            (value * 32_768.0).round() as i16
        })
        .collect();
    Some(SpeechChunk {
        pcm,
        end_ns: (end / 3).checked_mul(62_500)?,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn polls_follow_source_replacement_and_never_advance_playback() {
        let slot = Arc::new(SwapCell::empty());
        let reader = speech_audio(Arc::clone(&slot));
        assert!(reader.latest("a").is_none());
        let route = Arc::new(AudioControlHandle::new());
        slot.store(Some(Arc::clone(&route)));
        let store = super::super::new_store();
        assert!(route.set_source_audio("a", Some(Arc::clone(&store))));
        assert!(reader.latest("a").is_none());
        store.publish_samples(&[0.0, 1.0].repeat(48_000)).unwrap();
        let a = reader.latest("a").unwrap();
        assert_eq!(a.pcm, vec![16_384; 15_990]);
        assert_eq!(a.end_ns, 1_000_000_000);
        assert!(reader.latest("b").is_none());
        store.publish_samples(&[1.0; 4]).unwrap();
        let same = reader.latest("a").unwrap();
        assert_eq!(same.end_ns, a.end_ns);
        assert_eq!(same.pcm, a.pcm);
        store.publish_samples(&[1.0; 2]).unwrap();
        let next = reader.latest("a").unwrap();
        assert_eq!(next.end_ns, a.end_ns + 62_500);
        assert_eq!(next.pcm.get(..a.pcm.len()), Some(a.pcm.as_slice()));
        assert_eq!(store.read_cursor(), 0);
        assert!(route.set_source_audio("a", Some(super::super::new_store())));
        assert!(reader.latest("a").is_none());
        assert!(route.set_source_audio("a", None));
        assert!(reader.latest("a").is_none());
    }

    #[test]
    fn bounded_four_second_window_filters_out_of_band_audio() {
        let store = AudioStore::new(canonical_format(), 5 * 48_000);
        let cycle = [1.0, 1.0, 0.0, 0.0, -1.0, -1.0, 0.0, 0.0]; // 12 kHz stereo
        store.publish_samples(&cycle.repeat(60_000)).unwrap();
        let chunk = sample(&store).unwrap();
        assert_eq!(chunk.end_ns, 5_000_000_000);
        assert_eq!(chunk.pcm.len(), 64_000);
        assert!(chunk.pcm.iter().all(|x| x.unsigned_abs() < 256));
    }
}
