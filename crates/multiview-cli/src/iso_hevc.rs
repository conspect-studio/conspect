use super::*;

const RETENTION_CHECK: Duration = Duration::from_secs(60);
const RESTART_DELAY: Duration = Duration::from_secs(2);
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// Never hold the child lock over a disk access, sleep, or blocking wait.
struct Encoder(Arc<Mutex<std::process::Child>>);

impl Encoder {
    fn try_wait(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.0.lock().unwrap_or_else(PoisonError::into_inner).kill();
        while matches!(self.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub(super) fn run(source: multiview_config::Source, folder: PathBuf, shared: Arc<Shared>) {
    let Some(iso) = source.iso.as_ref() else {
        shared.set(
            State::Failing,
            Some("recording settings are missing".to_owned()),
        );
        shared.ended.store(true, Ordering::Release);
        return;
    };
    let segment_seconds = iso.segment.duration_seconds.max(1);
    let retention_seconds = iso.retention.keep_duration_seconds;
    let disk = match DiskAdmission::new(iso.disk, RecordingKind::Iso) {
        Some(disk) => disk,
        None => {
            shared.set(
                State::Failing,
                Some("disk limits cannot be used".to_owned()),
            );
            shared.ended.store(true, Ordering::Release);
            return;
        }
    };
    let (url, user_agent, referrer) = match &source.kind {
        multiview_config::SourceKind::Hls {
            url,
            user_agent,
            referrer,
        } => (url.clone(), user_agent.clone(), referrer.clone()),
        _ => {
            shared.set(State::Failing, Some("source is not HLS".to_owned()));
            shared.ended.store(true, Ordering::Release);
            return;
        }
    };
    let mut disk = disk;
    let mut next_prune = Instant::now();
    let mut sequence = 0_u64;
    while !shared.stop.load(Ordering::Acquire) {
        if Instant::now() >= next_prune {
            if let Some(seconds) = retention_seconds {
                super::prune_hevc(&folder, seconds);
            }
            next_prune = Instant::now() + RETENTION_CHECK;
        }
        let space = multiview_telemetry::recording_disk::probe(&folder);
        let decision = match disk.check(space) {
            DiskDecision::Disarm => disk.rearm(space),
            other => other,
        };
        if decision != DiskDecision::Allow {
            shared.set(State::DiskFull, Some("disk reserve reached".to_owned()));
            wait_or_stop(&shared, RESTART_DELAY);
            continue;
        }

        sequence = sequence.saturating_add(1);
        let mut command = std::process::Command::new("/usr/bin/ffmpeg");
        command.env_clear();
        command.args([
            "-hide_banner",
            "-stdin",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "http,https,tcp,tls,crypto",
            "-hwaccel",
            "cuda",
            "-hwaccel_output_format",
            "cuda",
            "-http_persistent",
            "1",
        ]);
        if let Some(ua) = &user_agent {
            command.args(["-user_agent", ua]);
        }
        if let Some(referrer) = &referrer {
            command.args(["-referer", referrer]);
        }
        command.args([
            "-rw_timeout",
            "10000000",
            "-i",
            &url,
            "-sn",
            "-dn",
            "-c:v",
            "hevc_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-b:v",
            "2M",
            "-cq",
            "23",
            "-maxrate",
            "4M",
            "-c:a",
            "copy",
            "-g",
            "50",
            "-f",
            "segment",
            "-segment_format",
            "matroska",
            "-reset_timestamps",
            "1",
            "-segment_time",
        ]);
        command.arg(segment_seconds.to_string()).args([
            "-segment_atclocktime",
            "1",
            "-strftime",
            "1",
        ]);
        // Segment muxing emits timestamped UTC names; this pattern stays unique per process.
        // Each segment is UTC stamped and sequence-qualified; the prefix is the
        // stable retention ownership marker for this source.
        let attempt = unix_ms();
        let pattern = folder.join(format!(
            "{}_{attempt}_%Y%m%dT%H%M%SZ_{sequence:06}.mkv",
            safe_name(&source.id)
        ));
        command.arg(pattern);
        command.env_remove("LD_LIBRARY_PATH");
        command.env("TZ", "UTC");
        if let Some(gpu) = std::env::var_os("MULTIVIEW_ISO_GPU") {
            command.env("CUDA_VISIBLE_DEVICES", gpu);
        }
        match command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let mut input = child.stdin.take();
                let child = Encoder(Arc::new(Mutex::new(child)));
                *shared
                    .encoder
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&child.0);
                shared.set(State::Waiting, None);
                let mut last_progress = Instant::now();
                let mut last_bytes = 0_u64;
                let mut last_segment: Option<String> = None;
                let attempt_prefix = format!("{}_{attempt}_", safe_name(&source.id));
                loop {
                    if shared.stop.load(Ordering::Acquire) {
                        if let Some(stdin) = input.as_mut() {
                            let _ = std::io::Write::write_all(stdin, b"q\n");
                            let _ = std::io::Write::flush(stdin);
                        }
                        let deadline = Instant::now() + Duration::from_millis(750);
                        while Instant::now() < deadline {
                            if matches!(child.try_wait(), Ok(Some(_))) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        break;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            shared.set(
                                State::Failing,
                                Some(format!("HEVC encoder exited: {status}")),
                            );
                            break;
                        }
                        Ok(None) => {
                            let space = multiview_telemetry::recording_disk::probe(&folder);
                            let admission = match disk.check(space) {
                                DiskDecision::Disarm => disk.rearm(space),
                                other => other,
                            };
                            if admission != DiskDecision::Allow {
                                shared
                                    .set(State::DiskFull, Some("disk reserve reached".to_owned()));
                                break;
                            }
                            if let Ok(entries) = std::fs::read_dir(&folder) {
                                let newest = entries
                                    .filter_map(Result::ok)
                                    .filter_map(|entry| {
                                        let name = entry.file_name();
                                        let name = name.to_string_lossy();
                                        (name.starts_with(&attempt_prefix)
                                            && name.ends_with(".mkv"))
                                        .then(|| {
                                            entry
                                                .metadata()
                                                .ok()
                                                .map(|m| (name.into_owned(), m.len()))
                                        })
                                        .flatten()
                                    })
                                    .max_by_key(|(name, _)| name.clone());
                                if let Some((segment, bytes)) = newest {
                                    if last_segment.as_deref() != Some(segment.as_str())
                                        || bytes > last_bytes
                                    {
                                        if let Some(old) = last_segment.replace(segment.clone()) {
                                            if old != segment {
                                                if let Ok(meta) = folder.join(old).metadata() {
                                                    shared.files.fetch_add(1, Ordering::AcqRel);
                                                    shared
                                                        .bytes
                                                        .fetch_add(meta.len(), Ordering::AcqRel);
                                                }
                                            }
                                        }
                                        if bytes > 0 {
                                            shared.set(State::Recording, None);
                                        }
                                        last_bytes = bytes;
                                        last_progress = Instant::now();
                                    }
                                }
                            }
                            if last_progress.elapsed() >= STALL_TIMEOUT {
                                shared
                                    .set(State::Failing, Some("HLS recording stalled".to_owned()));
                                break;
                            }
                            if Instant::now() >= next_prune {
                                if let Some(seconds) = retention_seconds {
                                    super::prune_hevc(&folder, seconds);
                                }
                                next_prune = Instant::now() + RETENTION_CHECK;
                            }
                            wait_or_stop(&shared, Duration::from_secs(1));
                        }
                        Err(_) => break,
                    }
                }
            }
            Err(_) => shared.set(State::Failing, Some("ffmpeg could not start".to_owned())),
        }
        if !shared.stop.load(Ordering::Acquire) {
            wait_or_stop(&shared, RESTART_DELAY);
        }
    }
    shared.set(State::Stopped, None);
    shared.ended.store(true, Ordering::Release);
}

fn wait_or_stop(shared: &Shared, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !shared.stop.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}
