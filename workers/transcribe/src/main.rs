//! murmela-transcribe-worker: runs transcribe.cpp models (GGUF, ggml with
//! Metal) for Murmela in a process of their own.
//!
//! Murmela keeps everything else: chunking at pauses, the dictionary prompt,
//! the quality checks and the recovery retries. This helper only turns one
//! audio chunk into text (Qwen3-ASR GGUF, Whisper `.bin`/GGUF), and finds the
//! speech in a file with Silero VAD. It lives apart from the app so that a GPU
//! crash here cannot take the app with it.
mod protocol;

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Instant;

use protocol::{BatchItem, Request, Response, Segment, VadKnobs, WhisperKnobs, PROTOCOL};
use transcribe_cpp::{
    Backend, BackendMask, Diarize, Model, ModelOptions, RunExtension, RunOptions, Session,
    TimestampKind, VadOptions, VadSession, WhisperRunOptions,
};

/// 16 kHz × 30 min. A chunk from Murmela is at most about 60 s; anything far
/// beyond this is a protocol error, not audio.
const MAX_SAMPLES: usize = 16_000 * 60 * 30;

struct Loaded {
    path: String,
    backend: String,
    /// `whisper`, `qwen3_asr`, …: Whisper takes its prompt and knobs through
    /// the family extension.
    arch: String,
    // The session holds its own reference to the model; keep both alive.
    session: Session,
    _model: Model,
}

/// The VAD model's own slot, next to the transcription model.
struct LoadedVad {
    path: String,
    session: VadSession,
    _model: Model,
}

#[derive(Default)]
struct State {
    loaded: Option<Loaded>,
    vad: Option<LoadedVad>,
}

fn main() {
    // A CPU fallback helper (started after a GPU crash or hang) must never let
    // the GPU driver load, not even to list devices.
    if std::env::args().any(|arg| arg == "--cpu") {
        let mask = BackendMask::for_backend(Backend::CpuAccel);
        if let Err(error) = transcribe_cpp::init_backends_with(None::<&std::path::Path>, mask) {
            eprintln!("murmela-transcribe-worker: CPU-only backend setup failed: {error}");
            exit_now(2);
        }
    }
    let mut protocol_out = match take_stdout_for_protocol() {
        Ok(file) => file,
        Err(error) => {
            eprintln!("murmela-transcribe-worker: cannot set up the protocol fd: {error}");
            exit_now(2);
        }
    };
    let mut input = BufReader::new(io::stdin().lock());
    let mut state = State::default();
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            // stdin closed: the app is done with us, or gone. Leave without
            // running destructors: ggml-metal's teardown can assert while a
            // command buffer is still in flight.
            Ok(0) | Err(_) => exit_now(0),
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => handle(request, &mut input, &mut state),
            Err(error) => {
                // The byte stream can no longer be trusted (a run's samples
                // may follow). Answer, then stop.
                let _ = send(
                    &mut protocol_out,
                    &Response::Error {
                        message: format!("bad request: {error}"),
                    },
                );
                exit_now(3);
            }
        };
        if send(&mut protocol_out, &response).is_err() {
            exit_now(0);
        }
    }
}

fn handle(request: Request, input: &mut impl Read, state: &mut State) -> Response {
    match request {
        Request::Hello => {
            let started = Instant::now();
            let devices = transcribe_cpp::devices()
                .into_iter()
                .map(|device| format!("{} ({})", device.description, device.kind))
                .collect();
            Response::Hello {
                protocol: PROTOCOL,
                version: transcribe_cpp::version(),
                devices,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }
        }
        Request::Load { model, backend } => load(model, &backend, &mut state.loaded),
        Request::Run {
            samples,
            language,
            prompt,
            timestamps,
            whisper,
            diarize,
            vocabulary,
        } => {
            if samples > MAX_SAMPLES {
                // The samples cannot be skipped safely; stop.
                eprintln!("murmela-transcribe-worker: refusing a run of {samples} samples");
                exit_now(3);
            }
            let pcm = read_samples(input, samples);
            let job = RunJob {
                language,
                prompt,
                timestamps,
                whisper,
                diarize,
                vocabulary,
            };
            run(&pcm, job, &mut state.loaded)
        }
        Request::RunBatch {
            lengths,
            language,
            prompt,
        } => {
            if lengths.is_empty() || lengths.iter().sum::<usize>() > MAX_SAMPLES {
                eprintln!("murmela-transcribe-worker: refusing a batch of {lengths:?} samples");
                exit_now(3);
            }
            let pcms: Vec<Vec<f32>> = lengths.iter().map(|&n| read_samples(input, n)).collect();
            run_batch(&pcms, language, prompt, &mut state.loaded)
        }
        Request::Vad {
            model,
            samples,
            options,
        } => {
            if samples > MAX_SAMPLES * 8 {
                eprintln!("murmela-transcribe-worker: refusing a VAD run of {samples} samples");
                exit_now(3);
            }
            let pcm = read_samples(input, samples);
            vad(model, &pcm, &options, &mut state.vad)
        }
    }
}

fn read_samples(input: &mut impl Read, samples: usize) -> Vec<f32> {
    let mut bytes = vec![0_u8; samples * 4];
    if input.read_exact(&mut bytes).is_err() {
        exit_now(0);
    }
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

fn run_options(language: Option<String>, prompt: Option<String>) -> RunOptions {
    RunOptions {
        language,
        prompt: prompt.filter(|value| !value.trim().is_empty()),
        timestamps: TimestampKind::None,
        ..RunOptions::default()
    }
}

/// Whisper takes its prompt as the family's initial prompt (whisper.cpp's
/// `initial_prompt`: `<|startofprev|>` + text, first 30 s window only) and
/// never carries text from one window into the next (Murmela's `no_context`).
fn whisper_run_options(
    language: Option<String>,
    prompt: Option<String>,
    timestamps: bool,
    knobs: Option<WhisperKnobs>,
) -> RunOptions {
    let knobs = knobs.unwrap_or_default();
    RunOptions {
        language,
        timestamps: if timestamps {
            TimestampKind::Segment
        } else {
            TimestampKind::None
        },
        family: Some(RunExtension::Whisper(WhisperRunOptions {
            initial_prompt: prompt.filter(|value| !value.trim().is_empty()),
            condition_on_prev_tokens: Some(false),
            temperature: knobs.temperature,
            temperature_inc: knobs.temperature_inc,
            compression_ratio_thold: knobs.compression_ratio_thold,
            logprob_thold: knobs.logprob_thold,
            no_speech_thold: knobs.no_speech_thold,
            ..WhisperRunOptions::default()
        })),
        ..RunOptions::default()
    }
}

fn run_batch(
    pcms: &[Vec<f32>],
    language: Option<String>,
    prompt: Option<String>,
    loaded: &mut Option<Loaded>,
) -> Response {
    let Some(current) = loaded.as_mut() else {
        return Response::Error {
            message: "no model loaded".to_string(),
        };
    };
    if inject_fault(&current.backend) {
        std::process::abort();
    }
    let started = Instant::now();
    let slices: Vec<&[f32]> = pcms.iter().map(Vec::as_slice).collect();
    match current.session.run_batch(&slices, &run_options(language, prompt)) {
        Ok(results) => Response::BatchResult {
            items: results
                .into_iter()
                .map(|result| match result {
                    Ok(transcript) => BatchItem {
                        text: Some(transcript.text),
                        language: transcript.language,
                        error: None,
                    },
                    Err(error) => BatchItem {
                        text: None,
                        language: None,
                        error: Some(format!("QWEN_INFERENCE_FAILED: {error}")),
                    },
                })
                .collect(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            footprint_bytes: phys_footprint(),
        },
        Err(error) => Response::Error {
            message: format!("QWEN_INFERENCE_FAILED: {error}"),
        },
    }
}

fn load(path: String, backend: &str, loaded: &mut Option<Loaded>) -> Response {
    if let Some(current) = loaded.as_ref() {
        if current.path == path {
            return Response::Loaded {
                backend: current.backend.clone(),
                load_ms: 0,
                footprint_bytes: phys_footprint(),
            };
        }
    }
    *loaded = None;
    let requested = match backend {
        "cpu" if transcribe_cpp::backend_available(Backend::CpuAccel) => Backend::CpuAccel,
        "cpu" => Backend::Cpu,
        _ => Backend::Auto,
    };
    let started = Instant::now();
    let model = match Model::load_with(
        &path,
        &ModelOptions {
            backend: requested,
            ..ModelOptions::default()
        },
    ) {
        Ok(model) => model,
        Err(error) => {
            return Response::Error {
                message: format!("MODEL_LOAD_FAILED: {error}"),
            }
        }
    };
    let session = match model.session() {
        Ok(session) => session,
        Err(error) => {
            return Response::Error {
                message: format!("MODEL_LOAD_FAILED: {error}"),
            }
        }
    };
    let backend = model.backend();
    let arch = model.arch();
    let load_ms = started.elapsed().as_millis() as u64;
    eprintln!("murmela-transcribe-worker: loaded {arch} on {backend} in {load_ms} ms");
    *loaded = Some(Loaded {
        path,
        backend: backend.clone(),
        arch,
        session,
        _model: model,
    });
    Response::Loaded {
        backend,
        load_ms,
        footprint_bytes: phys_footprint(),
    }
}

/// One `run` request's options.
struct RunJob {
    language: Option<String>,
    prompt: Option<String>,
    timestamps: bool,
    whisper: Option<WhisperKnobs>,
    diarize: bool,
    vocabulary: Vec<String>,
}

fn run(pcm: &[f32], job: RunJob, loaded: &mut Option<Loaded>) -> Response {
    let RunJob {
        language,
        prompt,
        timestamps,
        whisper,
        diarize,
        vocabulary,
    } = job;
    let Some(current) = loaded.as_mut() else {
        return Response::Error {
            message: "no model loaded".to_string(),
        };
    };
    if inject_fault(&current.backend) {
        std::process::abort();
    }
    let is_whisper = current.arch == "whisper";
    let is_moss = current.arch.contains("moss");
    let mut options = if is_whisper {
        whisper_run_options(language, prompt, timestamps, whisper)
    } else {
        run_options(language, prompt)
    };
    if !is_whisper {
        if timestamps {
            options.timestamps = TimestampKind::Segment;
        }
        if diarize {
            options.diarize = Diarize::On;
        }
        options.vocabulary = vocabulary;
    }
    let code = if is_whisper {
        "WHISPER_INFERENCE_FAILED"
    } else if is_moss {
        "MOSS_INFERENCE_FAILED"
    } else if current.arch.contains("cohere") {
        "COHERE_INFERENCE_FAILED"
    } else {
        "QWEN_INFERENCE_FAILED"
    };
    let result = current.session.run(pcm, &options);
    let truncated = current.session.was_truncated();
    match result {
        Ok(transcript) => {
            let mut segments: Vec<Segment> = if timestamps {
                transcript
                    .segments
                    .iter()
                    .map(|segment| Segment {
                        start_ms: segment.t0_ms,
                        end_ms: segment.t1_ms,
                        text: segment.text.clone(),
                        speaker: (diarize && segment.speaker_id > 0).then_some(segment.speaker_id),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut text = transcript.text;
            // MOSS sometimes leaves out its speaker tags; the runtime then
            // cannot parse the line and returns the `[start]text[end]`
            // markers as text. Read them here (plan D5, de-l01).
            let leaked = segments.is_empty() || segments.iter().any(|segment| has_time_marker(&segment.text));
            if is_moss && timestamps && leaked {
                if let Some(parsed) = parse_timed_markers(&transcript.raw_text) {
                    text = parsed
                        .iter()
                        .map(|segment| segment.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    segments = parsed;
                }
            }
            Response::Result {
                text,
                language: transcript.language,
                segments,
                truncated,
            mel_ms: transcript.timings.mel_ms,
            encode_ms: transcript.timings.encode_ms,
            decode_ms: transcript.timings.decode_ms,
            footprint_bytes: phys_footprint(),
            }
        }
        Err(error) => Response::Error {
            message: format!("{code}: {error}"),
        },
    }
}

/// A `[12.34]` time marker left in the text.
fn has_time_marker(text: &str) -> bool {
    text.split('[').skip(1).any(|piece| {
        piece
            .split_once(']')
            .is_some_and(|(tag, _)| !tag.is_empty() && tag.parse::<f64>().is_ok())
    })
}

/// Segments from MOSS's raw `[0.28][S01]text[2.32][3.22]text[7.71]` form:
/// a number in brackets opens or closes a timed piece; `[Sxx]` names the
/// speaker. None when the text holds no timed piece.
fn parse_timed_markers(raw: &str) -> Option<Vec<Segment>> {
    let mut segments = Vec::new();
    let mut open: Option<i64> = None;
    let mut speaker: Option<i32> = None;
    let mut text = String::new();
    let mut rest = raw;
    while let Some(start) = rest.find('[') {
        text.push_str(&rest[..start]);
        let Some(len) = rest[start..].find(']') else {
            text.push_str(&rest[start..]);
            break;
        };
        let tag = &rest[start + 1..start + len];
        rest = &rest[start + len + 1..];
        if let Ok(seconds) = tag.trim().parse::<f64>() {
            let at = (seconds * 1000.0).round() as i64;
            match open {
                None => {
                    open = Some(at);
                    text.clear();
                }
                Some(from) => {
                    let piece = text.trim();
                    if !piece.is_empty() {
                        segments.push(Segment {
                            start_ms: from,
                            end_ms: at.max(from),
                            text: piece.to_string(),
                            speaker,
                        });
                    }
                    open = None;
                    speaker = None;
                    text.clear();
                }
            }
        } else if let Some(id) = tag.strip_prefix('S').and_then(|id| id.parse::<i32>().ok()) {
            speaker = Some(id);
        } else {
            text.push('[');
            text.push_str(tag);
            text.push(']');
        }
    }
    (!segments.is_empty()).then_some(segments)
}

#[cfg(test)]
mod tests {
    use super::parse_timed_markers;

    #[test]
    fn moss_markers_become_segments() {
        let parsed = parse_timed_markers("[1.04]guten morgen[3.29][3.30][S02]statusbericht[5.41]").unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!((parsed[0].start_ms, parsed[0].end_ms, parsed[0].speaker), (1040, 3290, None));
        assert_eq!(parsed[0].text, "guten morgen");
        assert_eq!((parsed[1].start_ms, parsed[1].speaker), (3300, Some(2)));
        assert!(parse_timed_markers("plain text").is_none());
        assert!(super::has_time_marker("[1.04]guten morgen[3.29]"));
        assert!(!super::has_time_marker("Termin [Q3] steht"));
    }
}

fn vad(path: String, pcm: &[f32], knobs: &VadKnobs, slot: &mut Option<LoadedVad>) -> Response {
    if slot.as_ref().map(|vad| vad.path.as_str()) != Some(path.as_str()) {
        *slot = None;
        // Silero is tiny and sequential: the CPU is the right place for it.
        let backend = if transcribe_cpp::backend_available(Backend::CpuAccel) {
            Backend::CpuAccel
        } else {
            Backend::Cpu
        };
        let loaded = Model::load_with(
            &path,
            &ModelOptions {
                backend,
                ..ModelOptions::default()
            },
        )
        .and_then(|model| model.vad_session().map(|session| (model, session)));
        match loaded {
            Ok((model, session)) => {
                *slot = Some(LoadedVad {
                    path,
                    session,
                    _model: model,
                })
            }
            Err(error) => {
                return Response::Error {
                    message: format!("VAD_LOAD_FAILED: {error}"),
                }
            }
        }
    }
    let vad = slot.as_mut().expect("VAD loaded");
    let defaults = VadOptions::default();
    let options = VadOptions {
        threshold: knobs.threshold.unwrap_or(defaults.threshold),
        min_speech_ms: knobs.min_speech_ms.unwrap_or(defaults.min_speech_ms),
        min_silence_ms: knobs.min_silence_ms.unwrap_or(defaults.min_silence_ms),
        speech_pad_ms: knobs.speech_pad_ms.unwrap_or(defaults.speech_pad_ms),
        max_speech_ms: knobs.max_speech_ms.unwrap_or(defaults.max_speech_ms),
        ..defaults
    };
    let started = Instant::now();
    match vad.session.run(pcm, &options) {
        Ok(result) => Response::VadResult {
            segments: result
                .segments
                .iter()
                .map(|segment| [segment.start_sample, segment.end_sample])
                .collect(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        Err(error) => Response::Error {
            message: format!("VAD_FAILED: {error}"),
        },
    }
}

/// Test hook for the app's GPU → CPU retry: `MURMELA_TRANSCRIBE_FAULT=gpu-abort`
/// crashes a run on any non-CPU backend.
fn inject_fault(backend: &str) -> bool {
    std::env::var("MURMELA_TRANSCRIBE_FAULT").is_ok_and(|value| value == "gpu-abort")
        && !backend.to_ascii_lowercase().contains("cpu")
}

fn send(out: &mut File, response: &Response) -> io::Result<()> {
    let mut line = serde_json::to_vec(response).map_err(io::Error::other)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()
}

/// Moves the protocol to a duplicate of stdout and points fd 1 at stderr, so
/// a native library's `printf` can never corrupt a response.
fn take_stdout_for_protocol() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain fd duplication; the new fd is owned by the returned File.
    unsafe {
        let fd = libc::dup(libc::STDOUT_FILENO);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

fn exit_now(code: i32) -> ! {
    let _ = io::stderr().flush();
    // SAFETY: `_exit` only ends the process; nothing runs afterwards.
    unsafe { libc::_exit(code) }
}

/// The memory macOS charges to this process (Activity Monitor's "Memory"),
/// which counts the GPU buffers and the wired parts of the mapped model that
/// the resident set size leaves out.
#[cfg(target_os = "macos")]
fn phys_footprint() -> Option<u64> {
    /// `struct rusage_info_v0` from <sys/resource.h>.
    #[repr(C)]
    #[derive(Default)]
    struct RusageInfoV0 {
        uuid: [u8; 16],
        user_time: u64,
        system_time: u64,
        pkg_idle_wkups: u64,
        interrupt_wkups: u64,
        pageins: u64,
        wired_size: u64,
        resident_size: u64,
        phys_footprint: u64,
        proc_start_abstime: u64,
        proc_exit_abstime: u64,
    }
    extern "C" {
        fn proc_pid_rusage(pid: libc::c_int, flavor: libc::c_int, buffer: *mut RusageInfoV0) -> libc::c_int;
    }
    const RUSAGE_INFO_V0: libc::c_int = 0;
    let mut info = RusageInfoV0::default();
    // SAFETY: the V0 flavour writes exactly one rusage_info_v0.
    let status = unsafe { proc_pid_rusage(libc::getpid(), RUSAGE_INFO_V0, &mut info) };
    (status == 0).then_some(info.phys_footprint)
}

#[cfg(not(target_os = "macos"))]
fn phys_footprint() -> Option<u64> {
    None
}
