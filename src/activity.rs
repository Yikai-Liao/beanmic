use std::process::Command;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::watch,
    task::JoinHandle,
    time::{sleep, Duration},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureActivity {
    pub pipewire_clients: usize,
    pub vinput_recording: bool,
}
impl CaptureActivity {
    pub fn is_active(&self) -> bool {
        self.pipewire_clients > 0 || self.vinput_recording
    }
}

pub fn parse_source_id_and_client_count(
    sources_out: &str,
    outputs_out: &str,
    source_name: &str,
) -> usize {
    let Some(id) = sources_out.lines().find_map(|line| {
        let mut cols = line.split_whitespace();
        let id = cols.next()?;
        (cols.next()? == source_name).then_some(id)
    }) else {
        return 0;
    };
    outputs_out
        .lines()
        .filter(|line| line.split_whitespace().nth(1) == Some(id))
        .count()
}
pub fn count_pipewire_clients(source_name: &str) -> usize {
    let run = |args: &[&str]| {
        Command::new("pactl")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    parse_source_id_and_client_count(
        &run(&["list", "short", "sources"]),
        &run(&["list", "short", "source-outputs"]),
        source_name,
    )
}
pub fn is_default_source(source_name: &str) -> bool {
    Command::new("pactl")
        .arg("get-default-source")
        .output()
        .ok()
        .is_some_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == source_name
        })
}
pub fn spawn_monitor(source_name: String) -> (watch::Receiver<CaptureActivity>, JoinHandle<()>) {
    let (tx, rx) = watch::channel(CaptureActivity::default());
    let task = tokio::spawn(async move {
        let (vtx, mut vrx) = watch::channel(false);
        let vsource = source_name.clone();
        let _vtask = tokio::spawn(async move {
            loop {
                let conn = match zbus::Connection::session().await {
                    Ok(c) => c,
                    Err(_) => {
                        sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };
                let proxy = match zbus::Proxy::new(
                    &conn,
                    "org.fcitx.Vinput",
                    "/org/fcitx/Vinput",
                    "org.fcitx.Vinput.Service",
                )
                .await
                {
                    Ok(p) => p,
                    Err(_) => {
                        sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };
                let mut signals = match proxy.receive_signal("StatusChanged").await {
                    Ok(s) => s,
                    Err(_) => {
                        sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };
                use futures_util::StreamExt;
                while let Some(msg) = signals.next().await {
                    if let Ok(body) = msg.body().deserialize::<String>() {
                        let active = matches!(body.as_str(), "recording" | "command")
                            && is_default_source(&vsource);
                        let _ = vtx.send(active);
                    }
                }
                sleep(Duration::from_secs(2)).await;
            }
        });
        let mut state = CaptureActivity::default();
        loop {
            let mut child = match tokio::process::Command::new("pactl")
                .arg("subscribe")
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(_) => {
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let stdout = child.stdout.take().unwrap();
            let mut lines = BufReader::new(stdout).lines();
            let initial = tokio::task::spawn_blocking({
                let s = source_name.clone();
                move || count_pipewire_clients(&s)
            })
            .await
            .unwrap_or(0);
            if state.pipewire_clients != initial {
                state.pipewire_clients = initial;
                let _ = tx.send(state.clone());
            }
            loop {
                tokio::select! {
                    line = lines.next_line() => match line { Ok(Some(line)) if line.contains("source-output") || line.contains("source") => {
                        let count = tokio::task::spawn_blocking({ let s = source_name.clone(); move || count_pipewire_clients(&s) }).await.unwrap_or(0);
                        if state.pipewire_clients != count { state.pipewire_clients = count; let _ = tx.send(state.clone()); }
                    }, Ok(Some(_)) => {}, _ => break },
                    _ = sleep(Duration::from_secs(2)), if state.pipewire_clients > 0 => {
                        let count = tokio::task::spawn_blocking({ let s = source_name.clone(); move || count_pipewire_clients(&s) }).await.unwrap_or(0);
                        if state.pipewire_clients != count { state.pipewire_clients = count; let _ = tx.send(state.clone()); }
                    },
                    changed = vrx.changed() => if changed.is_ok() && state.vinput_recording != *vrx.borrow() { state.vinput_recording = *vrx.borrow(); let _ = tx.send(state.clone()); },
                }
            }
            let _ = child.kill().await;
            sleep(Duration::from_secs(2)).await;
        }
    });
    (rx, task)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counts_matching_outputs() {
        assert_eq!(
            parse_source_id_and_client_count(
                "1 beanmic_soundcore\n2 other",
                "7 1 x\n8 2 y\n9 1 z",
                "beanmic_soundcore"
            ),
            2
        );
    }
}
