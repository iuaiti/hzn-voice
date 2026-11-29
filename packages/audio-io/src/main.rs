mod framing;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use framing::{
    decode_frame, downsample_to_mono_48k, encode_frame, i16_slice_to_le_bytes, le_bytes_to_i16_vec,
    FrameType, CAPTURE_FRAME_SAMPLES, PLAYBACK_FRAME_SAMPLES, TARGET_SAMPLE_RATE,
};
use std::collections::VecDeque;
use std::env;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn print_devices_json() {
    let host = cpal::default_host();
    let inputs: Vec<String> = host
        .input_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default();
    let outputs: Vec<String> = host
        .output_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default();

    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', " ")
    };
    let in_json: Vec<String> = inputs.iter().map(|n| format!("\"{}\"", esc(n))).collect();
    let out_json: Vec<String> = outputs.iter().map(|n| format!("\"{}\"", esc(n))).collect();
    println!(
        "{{\"inputs\":[{}],\"outputs\":[{}]}}",
        in_json.join(","),
        out_json.join(",")
    );
}

fn find_input_device(host: &cpal::Host, name: Option<&str>) -> Option<cpal::Device> {
    name.and_then(|target| {
        host.input_devices()
            .ok()?
            .find(|d| d.name().ok().as_deref() == Some(target))
    })
    .or_else(|| host.default_input_device())
}

fn find_output_device(host: &cpal::Host, name: Option<&str>) -> Option<cpal::Device> {
    name.and_then(|target| {
        host.output_devices()
            .ok()?
            .find(|d| d.name().ok().as_deref() == Some(target))
    })
    .or_else(|| host.default_output_device())
}

fn start_capture_stream(
    host: &cpal::Host,
    input_name: Option<&str>,
    stdout: &Arc<Mutex<io::Stdout>>,
    send_status: &dyn Fn(&str),
) -> Option<cpal::Stream> {
    let in_dev = find_input_device(host, input_name)?;
    let default_cfg = in_dev.default_input_config().ok()?;
    let channels = default_cfg.channels() as usize;
    let rate = default_cfg.sample_rate().0;
    let cfg: StreamConfig = default_cfg.clone().into();
    let pending = Arc::new(Mutex::new(Vec::<i16>::new()));
    let stdout_cap = Arc::clone(stdout);

    let push_f32 = move |samples_f32: &[f32]| {
        let mono = downsample_to_mono_48k(samples_f32, channels, rate);
        if mono.is_empty() {
            return;
        }
        let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.extend_from_slice(&mono);
        while guard.len() >= CAPTURE_FRAME_SAMPLES {
            let frame_samples: Vec<i16> = guard.drain(..CAPTURE_FRAME_SAMPLES).collect();
            let wire = encode_frame(
                FrameType::CapturePcm,
                &i16_slice_to_le_bytes(&frame_samples),
            );
            if let Ok(mut out) = stdout_cap.lock() {
                let _ = out.write_all(&wire);
                let _ = out.flush();
            }
        }
    };

    let stream_res = match default_cfg.sample_format() {
        SampleFormat::F32 => in_dev.build_input_stream(
            &cfg,
            move |data: &[f32], _| push_f32(data),
            |err| eprintln!("capture error: {err}"),
            None,
        ),
        SampleFormat::I16 => in_dev.build_input_stream(
            &cfg,
            move |data: &[i16], _| {
                let f: Vec<f32> = data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                push_f32(&f);
            },
            |err| eprintln!("capture error: {err}"),
            None,
        ),
        SampleFormat::U16 => in_dev.build_input_stream(
            &cfg,
            move |data: &[u16], _| {
                let f: Vec<f32> = data
                    .iter()
                    .map(|&s| (f32::from(s) - 32768.0) / 32768.0)
                    .collect();
                push_f32(&f);
            },
            |err| eprintln!("capture error: {err}"),
            None,
        ),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    };

    let stream = stream_res.ok()?;
    stream.play().ok()?;
    send_status(&format!(
        "capture:ok:{}",
        in_dev.name().unwrap_or_else(|_| "default".into())
    ));
    Some(stream)
}

fn start_playback_stream(
    host: &cpal::Host,
    output_name: Option<&str>,
    playback_queue: &Arc<Mutex<VecDeque<i16>>>,
    send_status: &dyn Fn(&str),
) -> Option<cpal::Stream> {
    let out_dev = find_output_device(host, output_name)?;
    let default_cfg = out_dev.default_output_config().ok()?;
    let cfg = StreamConfig {
        channels: 2,
        sample_rate: cpal::SampleRate(TARGET_SAMPLE_RATE),
        buffer_size: cpal::BufferSize::Default,
    };
    let q = Arc::clone(playback_queue);
    let out_res = match default_cfg.sample_format() {
        SampleFormat::F32 => out_dev.build_output_stream(
            &cfg,
            move |data: &mut [f32], _| {
                let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
                for sample in data.iter_mut() {
                    *sample = guard
                        .pop_front()
                        .map_or(0.0, |s| f32::from(s) / 32768.0);
                }
            },
            |err| eprintln!("playback error: {err}"),
            None,
        ),
        SampleFormat::I16 => out_dev.build_output_stream(
            &cfg,
            move |data: &mut [i16], _| {
                let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
                for sample in data.iter_mut() {
                    *sample = guard.pop_front().unwrap_or(0);
                }
            },
            |err| eprintln!("playback error: {err}"),
            None,
        ),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    };

    let stream = out_res.ok()?;
    stream.play().ok()?;
    send_status(&format!(
        "playback:ok:{}",
        out_dev.name().unwrap_or_else(|_| "default".into())
    ));
    Some(stream)
}

fn run_bridge(input_name: Option<String>, output_name: Option<String>) {
    let host = cpal::default_host();
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let playback_queue: Arc<Mutex<VecDeque<i16>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(48_000)));

    let send_status = |msg: &str| {
        let frame = encode_frame(FrameType::Status, msg.as_bytes());
        if let Ok(mut out) = stdout.lock() {
            let _ = out.write_all(&frame);
            let _ = out.flush();
        }
    };

    let _in_stream = start_capture_stream(&host, input_name.as_deref(), &stdout, &send_status);
    let _out_stream = start_playback_stream(
        &host,
        output_name.as_deref(),
        &playback_queue,
        &send_status,
    );

    // Read framed playback PCM from stdin until EOF
    let mut stdin = io::stdin();
    let mut rx_buf = Vec::<u8>::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match stdin.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                rx_buf.extend_from_slice(&chunk[..n]);
                while let Some((kind, payload, consumed)) = decode_frame(&rx_buf) {
                    match kind {
                        FrameType::PlaybackPcm => {
                            let samples = le_bytes_to_i16_vec(payload);
                            let mut guard =
                                playback_queue.lock().unwrap_or_else(|e| e.into_inner());
                            // Cap buffered audio at ~200 ms (10 x 20ms frames) to avoid latency build-up.
                            while guard.len() > PLAYBACK_FRAME_SAMPLES * 10 {
                                guard.pop_front();
                            }
                            guard.extend(samples);
                        }
                        FrameType::Control => {
                            if payload == b"clear" {
                                let mut guard =
                                    playback_queue.lock().unwrap_or_else(|e| e.into_inner());
                                guard.clear();
                            }
                        }
                        FrameType::CapturePcm | FrameType::Status => {}
                    }
                    rx_buf.drain(..consumed);
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--list-devices") {
        print_devices_json();
        return;
    }

    let mut input_dev: Option<String> = None;
    let mut output_dev: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--input" && i + 1 < args.len() {
            input_dev = Some(args[i + 1].clone());
            i += 2;
        } else if args[i] == "--output" && i + 1 < args.len() {
            output_dev = Some(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }

    run_bridge(input_dev, output_dev);
}
