pub mod activity;
pub mod ble;
pub mod daemon;
pub mod opus;
pub mod pipewire;
pub mod protocol;
pub mod tray;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::time::Duration;
#[derive(Parser)]
#[command(name = "beanmic", about = "soundcore Work virtual microphone daemon")]
struct Cli {
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Probe {
        #[arg(long)]
        mac: Option<String>,
        #[arg(long)]
        scan_only: bool,
        #[arg(long, default_value_t = 5)]
        scan_seconds: u64,
    },
    TestLive {
        #[arg(long)]
        mac: Option<String>,
        #[arg(long, default_value_t = 3)]
        seconds: u64,
        #[arg(long, default_value_t = 2.0)]
        gain: f32,
        #[arg(long)]
        keep_recording: bool,
    },
    Run {
        #[arg(long)]
        mac: Option<String>,
        #[arg(long)]
        always_on: bool,
        #[arg(long)]
        set_default: bool,
        #[arg(long, default_value_t = 2.0)]
        gain: f32,
        #[arg(long)]
        no_auto_delete: bool,
        #[arg(long)]
        no_auto_wake: bool,
        #[arg(long, default_value_t = 180)]
        idle_stop_secs: u64,
        #[arg(long)]
        no_tray: bool,
        #[arg(long, default_value = "beanmic_soundcore")]
        source_name: String,
        #[arg(long, default_value = "BeanMic (soundcore Work)")]
        description: String,
        #[arg(long)]
        on_start_cmd: Option<String>,
        #[arg(long)]
        on_stop_cmd: Option<String>,
    },
}
#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new(if cli.verbose { "debug" } else { "info" })
            }),
        )
        .init();
    match cli.command {
        Command::Probe {
            mac,
            scan_only,
            scan_seconds,
        } => {
            let c = zbus::Connection::system().await?;
            let beans =
                ble::scan_beans(&c, Duration::from_secs(scan_seconds), mac.as_deref()).await?;
            let beans: Vec<_> = beans
                .into_iter()
                .filter(|b| {
                    mac.as_deref().is_none_or(|m| {
                        b.adv_mac
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(m))
                    })
                })
                .collect();
            for b in &beans {
                println!(
                    "{} {} RSSI {} adv_mac={:?} bound={:?}",
                    b.name, b.address, b.rssi, b.adv_mac, b.bound
                )
            }
            if scan_only {
                if let Some(first) = beans.first() {
                    let _ = ble::stop_discovery(&c, &first.adapter_path).await;
                }
                return Ok(());
            }
            let b = beans.into_iter().next().context("no bean found")?;
            let mut s = ble::D3200Session::connect(&c, &b.object_path, &b.adapter_path).await?;
            let res: Result<()> = async {
                s.handshake().await?;
                let i = s.device_info().await?.context("device info unavailable")?;
                println!("DeviceInfo: {i:#?}");
                println!("Files: {:#?}", s.list_files().await?);
                Ok(())
            }
            .await;
            s.link.disconnect().await;
            res?;
        }
        Command::TestLive {
            mac,
            seconds,
            gain,
            keep_recording,
        } => {
            let conn = zbus::Connection::system().await?;
            let beans = ble::scan_beans(&conn, Duration::from_secs(5), mac.as_deref()).await?;
            let bean = beans
                .into_iter()
                .find(|b| {
                    mac.as_deref().is_none_or(|m| {
                        b.adv_mac
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(m))
                    })
                })
                .context("no bean found")?;
            let mut mic =
                pipewire::PipeWireVirtualMic::start("beanmic_selftest", "BeanMic SelfTest", false)?;
            let mut session =
                ble::D3200Session::connect(&conn, &bean.object_path, &bean.adapter_path).await?;
            let result: Result<()> = async {
                session.handshake().await?;
                println!("DeviceInfo: {:#?}", session.device_info().await?);
                let files_before = session.list_files().await?;
                let mut packets = session.link.subscribe_packets();
                session.start_recording().await?;
                let started = std::time::Instant::now();
                let outcome: Result<()> = async {
                    let (fid, notified) = daemon::wait_recording_file(&mut session, &mut packets, Duration::from_secs(3)).await?;
                    let proven_new = notified && !files_before.iter().any(|f| f.id == fid);
                    let cache = std::path::PathBuf::from(std::env::var("HOME")?).join(".cache/beanmic-linux");
                    std::fs::create_dir_all(&cache)?;
                    let raw_path = cache.join("selftest.raw");
                    let output = std::fs::File::create(&raw_path)?;
                    let mut capture = tokio::process::Command::new("parecord")
                        .args(["--raw", "--rate=48000", "--channels=1", "--format=float32le", "--device=beanmic_selftest"])
                        .stdout(output).kill_on_drop(true).spawn().context("start parecord")?;
                    let mut frames = 0u64;
                    let mut max_peak = 0.0f32;
                    let mut refused = false;
                    let stream_result: Result<()> = async {
                        let mut decoder = opus::OpusStreamDecoder::new(48000, 1)?;
                        let mut decryptor = None;
                        let mut last_seq: Option<u32> = None;
                        session.start_realtime_stream(fid).await?;
                        let deadline = tokio::time::sleep(Duration::from_secs(seconds));
                        tokio::pin!(deadline);
                        loop {
                            tokio::select! {
                                _ = &mut deadline => break,
                                packet = packets.recv() => {
                                    let p = match packet {
                                        Ok(p) => p,
                                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                        Err(_) => anyhow::bail!("packet stream closed"),
                                    };
                                    match (p.kind, p.id) {
                                        (0x1a, 0x07) => {
                                            if p.payload.len() == 1 { refused = true; break; }
                                            if let Some(h) = protocol::FileHead::parse(&p.raw) {
                                                if h.error_code != 0 { refused = true; break; }
                                                decryptor = Some(session.crypto.file_decryptor(&h)?);
                                            }
                                        }
                                        (0x1a, 0x08) | (0x1a, 0x12) => {
                                            if let Some(d) = &decryptor {
                                                for s in protocol::parse_slices(&p.raw) {
                                                    if last_seq.is_none_or(|l| s.seq > l || l.saturating_sub(s.seq) > 100) {
                                                        last_seq = Some(s.seq);
                                                        if let Some((pcm, _)) = decoder.decode(&d.decrypt(s.seq, &s.data), gain) {
                                                            max_peak = pcm.iter().fold(max_peak, |peak, s| peak.max(s.abs()));
                                                            frames += 1;
                                                            mic.push_samples(&pcm);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        Ok(())
                    }.await;
                    let _ = capture.kill().await;
                    let _ = capture.wait().await;
                    let pause = session.pause_recording().await;
                    let stop = session.stop_recording().await;
                    let elapsed = started.elapsed().as_secs_f64();
                    let captured = std::fs::read(&raw_path);
                    let _ = std::fs::remove_file(&raw_path);
                    if !keep_recording && proven_new {
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        println!("Deleted test recording: {}", session.delete_file_safe(fid, elapsed).await?);
                    }
                    stream_result?;
                    pause?;
                    stop?;
                    let captured = captured?;
                    let samples: Vec<f32> = captured.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                    let cap_peak = samples.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
                    let rms = (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len().max(1) as f64).sqrt();
                    println!("Live test: file={fid}, frames={frames}, decoded_peak={max_peak:.6}, refused={refused}");
                    println!("PipeWire capture: samples={}, peak={cap_peak:.6}, RMS={rms:.6}", samples.len());
                    anyhow::ensure!(!refused, "realtime stream refused");
                    anyhow::ensure!(frames > 0, "no audio frames decoded");
                    anyhow::ensure!(cap_peak > 0.0, "PipeWire capture is silent");
                    Ok(())
                }.await;
                if outcome.is_err() {
                    let _ = session.pause_recording().await;
                    let _ = session.stop_recording().await;
                }
                outcome
            }.await;
            session.link.disconnect().await;
            mic.stop();
            result?;
        }
        Command::Run {
            mac,
            always_on,
            set_default,
            gain,
            no_auto_delete,
            no_auto_wake,
            idle_stop_secs,
            no_tray,
            source_name,
            description,
            on_start_cmd,
            on_stop_cmd,
        } => {
            daemon::BeanMicDaemon::run(daemon::DaemonConfig {
                mac,
                always_on,
                set_default,
                gain,
                auto_delete: !no_auto_delete,
                auto_wake: !no_auto_wake,
                idle_stop_secs,
                no_tray,
                source_name,
                description,
                on_start_cmd,
                on_stop_cmd,
            })
            .await?
        }
    }
    Ok(())
}
