# Short loops play from memory (R3, #1156)

**Problem.** A player that goes round a short clip decoded and scaled it again on every
lap. For a lossless 1080p clip of 2.2 s that kept one thread at 95 % of a core. A little
more load on the machine and its pictures would be late.

**Change.** A player keeps the finished pictures (tile size, with alpha when there is any)
of the lap it goes round. From the second lap on it shows those same pictures. They are
not decoded, scaled or copied again, so a lap is identical to the one before it.

- **When.** The clip vamps, or plays with the policy `loop`, and all pictures of the lap
  have been shown once. Until then, and in every other state, it decodes as before.
- **Bound.** At most 256 MiB for a clip and 512 MiB for all clips together. Room for the
  whole clip is taken before the first picture is kept. A clip that does not fit is
  decoded on every lap; it is never refused and never pushes another one out.
- **Loading another clip.** The pictures belong to the clip and leave with it: the opener
  thread frees them, not the player's thread. A new version of a clip has its own.
- **Leaving the lap.** The decoder has not moved while pictures came from memory. When
  playing goes on past the lap, it seeks to the next picture first, on the player's
  thread. That one seek can take longer than a tick for a clip with few key frames; the
  picture before it stays on air meanwhile.
- **Decoding that remains** uses up to four threads for the slices of one picture. That
  adds no delay, which threads for several pictures at once would. It shortens the time
  for a picture and not the work. Codecs without slices are not changed by it.
- **Invariants.** #1: the output samples the tile as before. #10: nothing is shared with a
  client; the pictures are shared references that only the player and readers hold.

**Limit.** All pictures of the lap have to be there. A clip whose declared length is longer
than its file never has them, so it is decoded on every lap as before. Its room stays
taken until it leaves the player.

**Also corrected.** An exit that was armed on a vamp whose last picture is the end of the
file was not taken there. With the policy `loop` the clip went round for ever; with the
others the player paused, so `black` and `auto_off` were not carried out. The exit is now
taken, as at a vamp that ends earlier. A vamp that ends before the file is not touched by
this: its exit is taken at `vamp_out`, before the end of the file is read.

**Tests.** A loop goes on without a repeated or missing picture after its file has been
emptied; leaving a held vamp shows the exact next picture; a clip that does not fit takes
no room; the exit is taken at the end of the clip. The gain on a production machine is
measured after release, as new pictures for each output.
