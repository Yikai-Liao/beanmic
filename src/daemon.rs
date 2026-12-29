use crate::{
    ble,
    opus::OpusStreamDecoder,
    pipewire::PipeWireVirtualMic,
    protocol::{self, DeviceInfo},
    tray::{TrayAction, TrayHandle, TrayState},
};
use anyhow::Result;
use std::{
    collections::HashSet,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub mac: Option<String>,
    pub always_on: bool,
    pub set_default: bool,
    pub gain: f32,
    pub auto_delete: bool,
    pub no_tray: bool,
    pub source_name: String,
    pub description: String,
    pub on_start_cmd: Option<String>,
    pub on_stop_cmd: Option<String>,
}
#[derive(serde::Serialize)]
struct Status {
    connected: bool,
    streaming: bool,
    source_name: String,
    firmware: String,
    always_on: bool,
    auto_delete: bool,
}
fn status_path() -> Result<PathBuf> {
    let p = PathBuf::from(std::env::var("HOME")?).join(".cache/beanmic-linux");
    std::fs::create_dir_all(&p)?;
    Ok(p.join("status.json"))
}
fn status(
    path: &PathBuf,
    connected: bool,
    streaming: bool,
    cfg: &DaemonConfig,
    info: Option<&DeviceInfo>,
    always_on: bool,
    auto_delete: bool,
) -> Result<()> {
    let tmp = path.with_file_name("status.json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec(&Status {
            connected,
            streaming,
            source_name: cfg.source_name.clone(),
            firmware: info.map_or_else(String::new, |i| i.firmware.clone()),
            always_on,
            auto_delete,
        })?,
    )?;
    std::fs::rename(tmp, path)?;
    Ok(())
}
fn cmd(s: Option<&str>) {
    if let Some(s) = s {
        let _ = std::process::Command::new("sh").args(["-c", s]).spawn();
    }
}
fn state(
    connected: bool,
    streaming: bool,
    cfg: &DaemonConfig,
    info: Option<&DeviceInfo>,
    always_on: bool,
    auto_delete: bool,
) -> TrayState {
    TrayState {
        connected,
        streaming,
        conn_label: if connected { "已连接" } else { "未连接" }.into(),
        firmware: info.map_or_else(String::new, |i| i.firmware.clone()),
        mic_battery: info.and_then(|i| i.mic_battery),
        mic_charging: info.is_some_and(|i| i.mic_charging),
        case_battery: info.and_then(|i| i.case_battery),
        always_on,
        auto_delete,
        source_name: cfg.source_name.clone(),
    }
}
pub(crate) async fn wait_recording_file(
    session: &mut ble::D3200Session,
    packets: &mut tokio::sync::broadcast::Receiver<protocol::Packet>,
    wait: Duration,
) -> Result<(u32, bool)> {
    let notification = tokio::time::timeout(wait, async {
        loop {
            match packets.recv().await {
                Ok(p) if (p.kind, p.id) == (0x1a, 0x06) => {
                    if let Some(bytes) = p.payload.get(..4) {
                        return Some(u32::from_le_bytes(bytes.try_into().unwrap()));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                _ => {}
            }
        }
    })
    .await;
    if let Ok(Some(fid)) = notification {
        return Ok((fid, true));
    }
    let files = session.list_files().await?;
    Ok((
        files
            .first()
            .ok_or_else(|| anyhow::anyhow!("no recording file available"))?
            .id,
        false,
    ))
}

pub struct BeanMicDaemon;
impl BeanMicDaemon {
    pub async fn run(cfg: DaemonConfig) -> Result<()> {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut mic =
            PipeWireVirtualMic::start(&cfg.source_name, &cfg.description, cfg.set_default)?;
        let path = status_path()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tray = if cfg.no_tray {
            None
        } else {
            TrayHandle::spawn(
                state(false, false, &cfg, None, cfg.always_on, cfg.auto_delete),
                tx.clone(),
            )
            .await
        };
        let _actions_sender = tx;
        let mut always = cfg.always_on;
        let mut auto = cfg.auto_delete;
        let mut pinned = cfg.mac.clone();
        let mut delay = Duration::from_secs(2);
        let mut stop = false;
        let result: Result<()> = async {
            let conn = zbus::Connection::system().await?;
            status(&path, false, false, &cfg, None, always, auto)?;
            while !stop {
                let found = tokio::select! {
                    found = ble::scan_beans(&conn, Duration::from_secs(5), pinned.as_deref()) => found,
                    _ = tokio::signal::ctrl_c() => break,
                    _ = terminate.recv() => break,
                    action = rx.recv() => {
                        match action {
                            Some(TrayAction::Quit) | None => break,
                            Some(TrayAction::ToggleAlwaysOn) => always = !always,
                            Some(TrayAction::ToggleAutoDelete) => auto = !auto,
                            _ => continue,
                        }
                        status(&path, false, false, &cfg, None, always, auto)?;
                        if let Some(t) = &tray { t.update(state(false, false, &cfg, None, always, auto)).await; }
                        continue;
                    }
                };
                let choice = found.ok().and_then(|v| {
                    v.into_iter().find(|b| {
                        pinned.as_deref().is_none_or(|m| {
                            b.adv_mac
                                .as_deref()
                                .is_some_and(|x| x.eq_ignore_ascii_case(m))
                        })
                    })
                });
                if let Some(bean) = choice {
                    if pinned.is_none() {
                        pinned = bean.adv_mac.clone()
                    }
                    if let Ok(mut session) =
                        ble::D3200Session::connect(&conn, &bean.object_path, &bean.adapter_path).await
                    {
                        let mut streaming_file_id: Option<u32> = None;
                        let mut proven_new_ids = HashSet::new();
                        let mut session_started_at: Option<Instant> = None;
                        let mut started_by_us = false;
                        let session_work = async {
                            session.handshake().await?;
                            let mut info = session.device_info().await.ok().flatten();
                            let mut last_seq: Option<u32> = None;
                            let mut last_frame_at: Option<Instant> = None;
                            let mut stream_refused = false;
                            let mut decoder = OpusStreamDecoder::new(48000, 1)?;
                            let mut decryptor = None;
                            let mut packets = session.link.subscribe_packets();
                            let mut disc = session.link.subscribe_disconnect();
                            let mut tick = tokio::time::interval(Duration::from_millis(2500));
                            status(&path, true, false, &cfg, info.as_ref(), always, auto)?;
                            if let Some(t) = &tray {
                                t.update(state(true, false, &cfg, info.as_ref(), always, auto))
                                    .await
                            }
                            let mut initial_file = None;
                            if info.as_ref().and_then(|i| i.recording) == Some(true) {
                                initial_file = session.list_files().await?.first().map(|f| f.id);
                            } else if always {
                                session.start_recording().await?;
                                started_by_us = true;
                                session_started_at = Some(Instant::now());
                                let (fid, proven) = wait_recording_file(
                                    &mut session,
                                    &mut packets,
                                    Duration::from_millis(2500),
                                )
                                .await?;
                                if proven {
                                    proven_new_ids.insert(fid);
                                }
                                initial_file = Some(fid);
                            }
                            if let Some(fid) = initial_file {
                                mic.clear();
                                decoder = OpusStreamDecoder::new(48000, 1)?;
                                last_seq = None;
                                session.start_realtime_stream(fid).await?;
                                streaming_file_id = Some(fid);
                                session_started_at.get_or_insert_with(Instant::now);
                                last_frame_at = Some(Instant::now());
                                cmd(cfg.on_start_cmd.as_deref());
                            }
                            let mut dirty = initial_file.is_some();
                            loop {
                                if dirty {
                                    status(
                                        &path,
                                        true,
                                        streaming_file_id.is_some(),
                                        &cfg,
                                        info.as_ref(),
                                        always,
                                        auto,
                                    )?;
                                    if let Some(t) = &tray {
                                        t.update(state(
                                            true,
                                            streaming_file_id.is_some(),
                                            &cfg,
                                            info.as_ref(),
                                            always,
                                            auto,
                                        ))
                                        .await;
                                    }
                                    dirty = false;
                                }
                                let mut finish = false;
                                tokio::select! {
                                    packet = packets.recv() => {
                                        let p = match packet {
                                            Ok(p) => p,
                                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                            Err(_) => break,
                                        };
                                        match (p.kind, p.id) {
                                            (0x1a, 0x06) => {
                                                if let Some(bytes) = p.payload.get(..4) {
                                                    let fid = u32::from_le_bytes(bytes.try_into()?);
                                                    proven_new_ids.insert(fid);
                                                    if streaming_file_id.is_none() {
                                                        mic.clear();
                                                        decoder = OpusStreamDecoder::new(48000, 1)?;
                                                        last_seq = None;
                                                        decryptor = None;
                                                        stream_refused = false;
                                                        session.start_realtime_stream(fid).await?;
                                                        streaming_file_id = Some(fid);
                                                        session_started_at.get_or_insert_with(Instant::now);
                                                        last_frame_at = Some(Instant::now());
                                                        cmd(cfg.on_start_cmd.as_deref());
                                                        dirty = true;
                                                    }
                                                }
                                            }
                                            (0x1a, 0x07) => {
                                                if p.payload.len() == 1 {
                                                    stream_refused = true;
                                                    decryptor = None;
                                                } else if let Some(h) = protocol::FileHead::parse(&p.raw) {
                                                    stream_refused = h.error_code != 0;
                                                    decryptor = session.crypto.file_decryptor(&h).ok();
                                                }
                                            }
                                            (0x1a, 0x08) | (0x1a, 0x12) => {
                                                if let Some(d) = &decryptor {
                                                    for s in protocol::parse_slices(&p.raw) {
                                                        if streaming_file_id.is_some() && last_seq.is_none_or(|l| s.seq > l || l.saturating_sub(s.seq) > 100) {
                                                            last_seq = Some(s.seq);
                                                            let raw = d.decrypt(s.seq, &s.data);
                                                            if let Some((pcm, _)) = decoder.decode(&raw, cfg.gain) {
                                                                mic.push_samples(&pcm);
                                                                last_frame_at = Some(Instant::now());
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            (1, 3) | (1, 4) => {
                                                let updated = session.device_info().await.ok().flatten();
                                                dirty |= updated != info;
                                                info = updated;
                                            }
                                            (0x18, 0x82) if matches!(p.payload.first(), Some(0x00 | 0x02)) => finish = true,
                                            _ => {}
                                        }
                                    }
                                    _ = disc.changed() => break,
                                    _ = tick.tick() => {
                                        if let Some(fid) = streaming_file_id.filter(|_| !stream_refused && last_frame_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(4))) {
                                            match session.device_info().await {
                                                Ok(Some(i)) => {
                                                    let recording = i.recording == Some(true);
                                                    dirty |= info.as_ref() != Some(&i);
                                                    info = Some(i);
                                                    if recording {
                                                        let newest = session.list_files().await?.first().map_or(fid, |f| f.id);
                                                        mic.clear();
                                                        decoder = OpusStreamDecoder::new(48000, 1)?;
                                                        last_seq = None;
                                                        decryptor = None;
                                                        session.start_realtime_stream(newest).await?;
                                                        streaming_file_id = Some(newest);
                                                        last_frame_at = Some(Instant::now());
                                                    } else { finish = true; }
                                                }
                                                Ok(None) => {}
                                                Err(_) => break,
                                            }
                                        }
                                    }
                                    action = rx.recv() => match action {
                                        Some(TrayAction::ToggleRecording) => {
                                            if streaming_file_id.is_some() {
                                                session.pause_recording().await?;
                                                session.stop_recording().await?;
                                                finish = true;
                                            } else {
                                                session.start_recording().await?;
                                                started_by_us = true;
                                                session_started_at = Some(Instant::now());
                                            }
                                        }
                                        Some(TrayAction::ToggleAlwaysOn) => {
                                            always = !always;
                                            dirty = true;
                                            if always && streaming_file_id.is_none() {
                                                session.start_recording().await?;
                                                started_by_us = true;
                                                session_started_at = Some(Instant::now());
                                            }
                                        }
                                        Some(TrayAction::ToggleAutoDelete) => { auto = !auto; dirty = true; }
                                        Some(TrayAction::Reconnect) => break,
                                        Some(TrayAction::Quit) | None => { stop = true; break; }
                                    },
                                }
                                if finish {
                                    if let Some(fid) = streaming_file_id.take() {
                                        tokio::time::sleep(Duration::from_millis(300)).await;
                                        cmd(cfg.on_stop_cmd.as_deref());
                                        let elapsed = session_started_at
                                            .take()
                                            .map_or(0.0, |t| t.elapsed().as_secs_f64());
                                        last_seq = None;
                                        last_frame_at = None;
                                        stream_refused = false;
                                        started_by_us = false;
                                        decryptor = None;
                                        status(&path, true, false, &cfg, info.as_ref(), always, auto)?;
                                        if let Some(t) = &tray {
                                            t.update(state(
                                                true,
                                                false,
                                                &cfg,
                                                info.as_ref(),
                                                always,
                                                auto,
                                            ))
                                            .await;
                                        }
                                        dirty = false;
                                        if auto && proven_new_ids.remove(&fid) {
                                            tokio::time::sleep(Duration::from_millis(1200)).await;
                                            if let Err(error) =
                                                session.delete_file_safe(fid, elapsed).await
                                            {
                                                tracing::warn!(%error, "safe deletion failed");
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(())
                        };
                        let session_result: Result<()> = tokio::select! {
                            result = session_work => result,
                            _ = tokio::signal::ctrl_c() => { stop = true; Ok(()) }
                            _ = terminate.recv() => { stop = true; Ok(()) }
                        };
                        if started_by_us {
                            let _ = session.pause_recording().await;
                            let _ = session.stop_recording().await;
                            if let Some(fid) =
                                streaming_file_id.filter(|fid| auto && proven_new_ids.contains(fid))
                            {
                                let elapsed =
                                    session_started_at.map_or(0.0, |t| t.elapsed().as_secs_f64());
                                tokio::time::sleep(Duration::from_millis(1200)).await;
                                let _ = session.delete_file_safe(fid, elapsed).await;
                            }
                        }
                        if let Err(error) = session_result { tracing::warn!(%error, "session ended"); }
                        let _ = session.link.disconnect().await;
                        status(&path, false, false, &cfg, None, always, auto)?;
                        if let Some(t) = &tray {
                            t.update(state(false, false, &cfg, None, always, auto))
                                .await;
                        }
                    }
                }
                delay = std::cmp::min(delay * 2, Duration::from_secs(15));
                if !stop {
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = tokio::signal::ctrl_c() => stop = true,
                        _ = terminate.recv() => stop = true,
                    }
                }
            }
            Ok(())
        }.await;
        if let Some(t) = tray {
            t.shutdown().await
        }
        mic.stop();
        result
    }
}
