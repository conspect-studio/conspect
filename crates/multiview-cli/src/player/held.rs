//! The finished pictures of a short clip that plays round and round (#1156).
//!
//! Decoding the same two seconds on every lap cost most of a core. After the first lap
//! the pictures are shown from memory, the very ones that were shown before. A clip
//! that does not fit is decoded on every lap, as it always was.

use std::sync::Arc;

use multiview_compositor::pipeline::Nv12Image;

use super::{
    AudioDeckBudget, AudioDeckLease, EofPolicy, MediaPlayer, MediaPlayerState, PlayerAction,
    PlayoutGeometry,
};

/// The most one clip may hold.
const CLIP_BYTES: usize = 256 * 1024 * 1024;
/// The most all clips may hold, also those on their way in or out.
const ALL_BYTES: usize = 512 * 1024 * 1024;

static BUDGET: AudioDeckBudget = AudioDeckBudget::new(ALL_BYTES);

/// The frames `[start, end)` that `player` goes round, if it goes round.
fn lap(player: &MediaPlayer, eof_policy: EofPolicy) -> Option<(u64, u64)> {
    let geometry = player.geometry();
    match player.state() {
        MediaPlayerState::Vamping { .. } => Some((geometry.vamp_in(), geometry.vamp_out())),
        MediaPlayerState::Playing if matches!(eof_policy, EofPolicy::Loop) => {
            Some((geometry.in_point(), geometry.out_point()))
        }
        _ => None,
    }
}

fn bytes_of(image: &Nv12Image) -> usize {
    image.y_plane().len() + image.uv_plane().len() + image.alpha_plane().map_or(0, <[u8]>::len)
}

/// The pictures of one clip, by source frame. Moves and retires with the clip, so the
/// opener thread frees them and not the player's.
#[derive(Default)]
pub(crate) struct HeldPictures {
    /// The source frame of the first entry.
    first: u64,
    pictures: Vec<Option<Arc<Nv12Image>>>,
    /// Bytes a picture may have; every one is admitted before it is kept.
    each: usize,
    lease: Option<AudioDeckLease>,
    /// It does not fit: not asked again.
    refused: bool,
}

/// What [`HeldPictures::next`] shows.
pub(crate) struct Shown {
    pub(crate) action: PlayerAction,
    /// The source frame and its picture, when there is a new one.
    pub(crate) picture: Option<(u64, Arc<Nv12Image>)>,
}

impl HeldPictures {
    /// Keep `image`, shown as source frame `index`, if `player` goes round.
    pub(crate) fn keep(
        &mut self,
        player: &MediaPlayer,
        eof_policy: EofPolicy,
        index: u64,
        image: &Arc<Nv12Image>,
    ) {
        if lap(player, eof_policy).is_some() {
            self.keep_within(player.geometry(), index, image, CLIP_BYTES, &BUDGET);
        }
    }

    /// Decode every lap, as a clip that does not fit.
    #[cfg(test)]
    pub(crate) fn refuse(&mut self) {
        *self = Self {
            refused: true,
            ..Self::default()
        };
    }

    fn keep_within(
        &mut self,
        geometry: &PlayoutGeometry,
        index: u64,
        image: &Arc<Nv12Image>,
        most: usize,
        budget: &'static AudioDeckBudget,
    ) {
        if self.refused {
            return;
        }
        let bytes = bytes_of(image);
        if self.lease.is_none() {
            let count = usize::try_from(geometry.trimmed_len()).unwrap_or(usize::MAX);
            let lease = count
                .checked_mul(bytes)
                .filter(|total| *total <= most)
                .and_then(|total| budget.reserve(total).ok());
            if lease.is_none() {
                self.refused = true;
                return;
            }
            self.lease = lease;
            self.first = geometry.in_point();
            self.each = bytes;
            self.pictures.resize(count, None);
        }
        let slot = index
            .checked_sub(self.first)
            .and_then(|at| usize::try_from(at).ok())
            .and_then(|at| self.pictures.get_mut(at));
        if let Some(slot) = slot {
            if bytes <= self.each {
                *slot = Some(Arc::clone(image));
            }
        }
    }

    fn get(&self, index: u64) -> Option<&Arc<Nv12Image>> {
        let at = usize::try_from(index.checked_sub(self.first)?).ok()?;
        self.pictures.get(at)?.as_ref()
    }

    /// Show source frame `frame_index` and move on, if the whole lap is held. `None`
    /// changes nothing: the caller decodes.
    pub(crate) fn next(
        &self,
        player: &mut MediaPlayer,
        eof_policy: EofPolicy,
        frame_index: &mut u64,
    ) -> Option<Shown> {
        let (start, end) = lap(player, eof_policy)?;
        if *frame_index < start || !(start..end).all(|index| self.get(index).is_some()) {
            return None;
        }
        let mut action = player.on_decoded(*frame_index);
        if let PlayerAction::SeekFlushTo { frame } = action {
            // The end of a lap: the first picture of the next one is due in this tick.
            *frame_index = frame;
            action = player.on_decoded(frame);
        }
        let index = *frame_index;
        *frame_index = index.saturating_add(1);
        let picture = matches!(action, PlayerAction::Publish { .. })
            .then(|| self.get(index).map(|image| (index, Arc::clone(image))))
            .flatten();
        Some(Shown { action, picture })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;
    use multiview_compositor::pipeline::CanvasColor;
    use multiview_core::time::{MediaTime, Rational};

    fn image() -> Arc<Nv12Image> {
        Arc::new(Nv12Image::solid(4, 2, 16, 128, 128, CanvasColor::default().output_tag()).unwrap())
    }

    fn geometry(frames: u64) -> PlayoutGeometry {
        PlayoutGeometry::new(0, frames, 1, 3, Rational::new(25, 1)).unwrap()
    }

    #[test]
    fn a_clip_that_does_not_fit_is_not_held_and_takes_no_room() {
        static ROOM: AudioDeckBudget = AudioDeckBudget::new(100);
        let picture = image();
        let bytes = bytes_of(&picture);
        assert_eq!(bytes, 12);
        for (frames, most) in [(5, 59), (9, 1_000)] {
            let mut held = HeldPictures::default();
            held.keep_within(&geometry(frames), 0, &picture, most, &ROOM);
            assert!(held.get(0).is_none());
            assert_eq!(ROOM.used(), 0);
        }
        let mut held = HeldPictures::default();
        held.keep_within(&geometry(5), 0, &picture, 60, &ROOM);
        assert!(held.get(0).is_some());
        assert_eq!(ROOM.used(), 60, "room for the whole clip is taken at once");
        drop(held);
        assert_eq!(ROOM.used(), 0);
    }

    #[test]
    fn nothing_is_shown_from_memory_before_the_whole_lap_is_there() {
        let mut player = MediaPlayer::new(geometry(5), EofPolicy::Loop, MediaTime::ZERO);
        player.vamp(MediaTime::ZERO);
        let (mut held, mut at) = (HeldPictures::default(), 1);
        held.keep(&player, EofPolicy::Loop, 1, &image());
        assert!(held.next(&mut player, EofPolicy::Loop, &mut at).is_none());
        assert_eq!(at, 1);
        held.keep(&player, EofPolicy::Loop, 2, &image());
        let mut shown = Vec::new();
        for _ in 0..5 {
            let next = held.next(&mut player, EofPolicy::Loop, &mut at).unwrap();
            shown.push(next.picture.unwrap().0);
        }
        assert_eq!(shown, [1, 2, 1, 2, 1], "every tick shows a new picture");
        // Armed, the lap runs to its end and stops there.
        player.arm_exit();
        let last = held.next(&mut player, EofPolicy::Loop, &mut at).unwrap();
        assert_eq!(last.picture.unwrap().0, 2);
        let end = held.next(&mut player, EofPolicy::Loop, &mut at).unwrap();
        assert!(end.picture.is_none());
        assert_eq!(player.state(), MediaPlayerState::Holding);
    }
}
