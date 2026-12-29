use std::{
    collections::VecDeque,
    fs,
    os::fd::RawFd,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
#[derive(Default, Clone, Debug)]
pub struct AudioStats {
    pub pushed: u64,
    pub dropped: u64,
    pub underruns: u64,
    pub written_blocks: u64,
    pub silence_blocks: u64,
    pub dropped_pipe_full: u64,
}
pub struct AudioRingBuffer {
    blocks: VecDeque<[f32; 960]>,
    pending: Vec<f32>,
    max_blocks: usize,
    prebuffer_blocks: usize,
    primed: bool,
    pub stats: AudioStats,
}
impl AudioRingBuffer {
    pub fn new(max_blocks: usize, prebuffer_blocks: usize) -> Self {
        Self {
            blocks: VecDeque::new(),
            pending: Vec::new(),
            max_blocks,
            prebuffer_blocks,
            primed: false,
            stats: AudioStats::default(),
        }
    }
    pub fn push_samples(&mut self, s: &[f32]) {
        self.pending.extend_from_slice(s);
        while self.pending.len() >= 960 {
            let b: Vec<f32> = self.pending.drain(..960).collect();
            let mut a = [0.; 960];
            a.copy_from_slice(&b);
            if self.blocks.len() >= self.max_blocks {
                self.blocks.pop_front();
                self.stats.dropped += 1
            }
            self.blocks.push_back(a);
            self.stats.pushed += 1
        }
    }
    pub fn pop_block(&mut self) -> ([f32; 960], bool) {
        if !self.primed && self.blocks.len() >= self.prebuffer_blocks {
            self.primed = true
        }
        if self.primed {
            if let Some(b) = self.blocks.pop_front() {
                return (b, true);
            }
            self.primed = false
        }
        self.stats.underruns += 1;
        ([0.; 960], false)
    }
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.pending.clear();
        self.primed = false
    }
    pub fn buffered_ms(&self) -> u64 {
        self.blocks.len() as u64 * 20
    }
}
impl Default for AudioRingBuffer {
    fn default() -> Self {
        Self::new(12, 2)
    }
}
pub struct PipeWireVirtualMic {
    path: PathBuf,
    fd: Option<RawFd>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    module: Option<String>,
    ring: Arc<Mutex<AudioRingBuffer>>,
    source_name: String,
    previous_default: Option<String>,
}
impl PipeWireVirtualMic {
    pub fn start(source_name: &str, description: &str, set_default: bool) -> anyhow::Result<Self> {
        let previous_default = if set_default {
            std::process::Command::new("pactl")
                .args(["get-default-source"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        } else {
            None
        };
        let home = std::env::var("HOME")?;
        let dir = PathBuf::from(home).join(".cache/beanmic-linux");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{source_name}.fifo"));
        let list = std::process::Command::new("pactl")
            .args(["list", "short", "modules"])
            .output()?;
        for line in String::from_utf8_lossy(&list.stdout).lines() {
            if line.contains("module-pipe-source") && line.contains(source_name) {
                let id = line.split_whitespace().next().unwrap_or("");
                let _ = std::process::Command::new("pactl")
                    .args(["unload-module", id])
                    .status();
            }
        }
        let _ = fs::remove_file(&path);
        let escaped_description = description.replace('"', "\\\"");
        let ring = Arc::new(Mutex::new(AudioRingBuffer::default()));
        let ring_worker = Arc::clone(&ring);
        let output = std::process::Command::new("pactl")
            .args([
                "load-module",
                "module-pipe-source",
                &format!("source_name={source_name}"),
                &format!("file={}", path.display()),
                "format=float32le",
                "rate=48000",
                "channels=1",
                &format!("source_properties=device.description=\"{escaped_description}\""),
            ])
            .output()?;
        anyhow::ensure!(output.status.success(), "pactl load-module failed");
        let module = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !path.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10))
        }
        let fd = unsafe {
            libc::open(
                std::ffi::CString::new(path.to_string_lossy().as_bytes())?.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK,
            )
        };
        anyhow::ensure!(fd >= 0, "open FIFO failed");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = thread::spawn(move || {
            let mut next = Instant::now();
            while !flag.load(Ordering::Relaxed) {
                next += Duration::from_millis(20);
                let (block, is_audio) = ring_worker.lock().unwrap().pop_block();
                let mut bytes = [0u8; 3840];
                for (i, sample) in block.iter().enumerate() {
                    bytes[i * 4..i * 4 + 4].copy_from_slice(&sample.to_le_bytes());
                }
                let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
                let mut guard = ring_worker.lock().unwrap();
                if written == bytes.len() as isize {
                    if is_audio {
                        guard.stats.written_blocks += 1;
                    } else {
                        guard.stats.silence_blocks += 1;
                    }
                } else if written < 0
                    && (std::io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN)
                        || std::io::Error::last_os_error().raw_os_error()
                            == Some(libc::EWOULDBLOCK))
                {
                    guard.stats.dropped_pipe_full += 1;
                }
                drop(guard);
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                } else if now.duration_since(next) > Duration::from_millis(200) {
                    next = now;
                }
            }
        });
        if set_default {
            let _ = std::process::Command::new("pactl")
                .args(["set-default-source", source_name])
                .status();
        }
        Ok(Self {
            path,
            fd: Some(fd),
            stop,
            worker: Some(worker),
            module: Some(module),
            ring,
            source_name: source_name.to_owned(),
            previous_default,
        })
    }

    pub fn set_as_default(&mut self, enable: bool) {
        if enable {
            if self.previous_default.is_none() {
                self.previous_default = std::process::Command::new("pactl")
                    .arg("get-default-source")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                    .filter(|s| s != &self.source_name);
            }
            let _ = std::process::Command::new("pactl")
                .args(["set-default-source", &self.source_name])
                .status();
        } else if let Some(previous) = self.previous_default.take() {
            let _ = std::process::Command::new("pactl")
                .args(["set-default-source", &previous])
                .status();
        }
    }
    pub fn is_default(&self) -> bool {
        std::process::Command::new("pactl")
            .arg("get-default-source")
            .output()
            .ok()
            .is_some_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == self.source_name
            })
    }

    pub fn push_samples(&self, samples: &[f32]) {
        self.ring.lock().unwrap().push_samples(samples);
    }

    pub fn clear(&self) {
        self.ring.lock().unwrap().clear();
    }

    pub fn buffered_ms(&self) -> u64 {
        self.ring.lock().unwrap().buffered_ms()
    }

    pub fn stats(&self) -> AudioStats {
        self.ring.lock().unwrap().stats.clone()
    }

    pub fn source_name(&self) -> &str {
        &self.source_name
    }
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        if let Some(fd) = self.fd.take() {
            unsafe {
                libc::close(fd);
            }
        }
        if let Some(module) = self.module.take() {
            let _ = std::process::Command::new("pactl")
                .args(["unload-module", &module])
                .status();
        }
        if let Some(previous) = self.previous_default.take() {
            let _ = std::process::Command::new("pactl")
                .args(["set-default-source", &previous])
                .status();
        }
        let _ = fs::remove_file(&self.path);
    }
}
impl Drop for PipeWireVirtualMic {
    fn drop(&mut self) {
        self.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prebuffer_then_audio() {
        let mut b = AudioRingBuffer::new(4, 2);
        assert!(!b.pop_block().1);
        b.push_samples(&vec![1.; 1920]);
        assert!(b.pop_block().1);
    }
    #[test]
    fn overflow_drops_oldest() {
        let mut b = AudioRingBuffer::new(2, 1);
        b.push_samples(&vec![1.; 2880]);
        assert_eq!(b.stats.dropped, 1);
        assert_eq!(b.pop_block().0[0], 1.);
    }
    #[test]
    fn underrun_repriming() {
        let mut b = AudioRingBuffer::new(2, 1);
        b.push_samples(&vec![1.; 960]);
        assert!(b.pop_block().1);
        assert!(!b.pop_block().1);
        b.push_samples(&vec![2.; 960]);
        assert!(b.pop_block().1);
    }
    #[test]
    fn clear_resets() {
        let mut b = AudioRingBuffer::default();
        b.push_samples(&vec![1.; 960]);
        b.clear();
        assert_eq!(b.buffered_ms(), 0);
        assert!(!b.pop_block().1);
    }
}
