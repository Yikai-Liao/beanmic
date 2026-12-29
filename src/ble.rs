use crate::protocol::{
    self, BindingCredentials, Cmd, DeviceInfo, FileListReply, FrameAssembler, Packet,
    RecordingFile, SessionCrypto,
};
use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{broadcast, oneshot, watch, Mutex};
use tokio::time::{sleep, timeout};
use zbus::{
    fdo,
    zvariant::{OwnedValue, Value},
};

const BLUEZ: &str = "org.bluez";
const ADAPTER1: &str = "org.bluez.Adapter1";
const DEVICE1: &str = "org.bluez.Device1";
const GATT: &str = "org.bluez.GattCharacteristic1";

#[derive(Clone, Debug)]
pub struct DiscoveredBean {
    pub object_path: String,
    pub adapter_path: String,
    pub address: String,
    pub name: String,
    pub rssi: i16,
    pub adv_mac: Option<String>,
    pub bound: Option<bool>,
    pub service_match: bool,
}

fn owned_string(value: &OwnedValue) -> Option<String> {
    value.downcast_ref::<String>().ok()
}
fn owned_i16(value: &OwnedValue) -> Option<i16> {
    value.downcast_ref::<i16>().ok()
}
fn owned_strings(value: &OwnedValue) -> Option<Vec<String>> {
    match &**value {
        Value::Array(values) => values
            .iter()
            .map(|value| value.downcast_ref::<String>().ok())
            .collect(),
        _ => None,
    }
}
fn owned_bytes(value: &Value<'_>) -> Option<Vec<u8>> {
    match value {
        Value::Array(values) => {
            let mut bytes = Vec::with_capacity(values.len());
            for value in values.iter() {
                bytes.push(value.downcast_ref::<u8>().ok()?);
            }
            Some(bytes)
        }
        _ => None,
    }
}
fn owned_manufacturer(value: &OwnedValue) -> Option<Vec<u8>> {
    owned_bytes(value)
}

async fn managed(
    conn: &zbus::Connection,
) -> Result<
    HashMap<
        zbus::zvariant::OwnedObjectPath,
        HashMap<zbus::names::OwnedInterfaceName, HashMap<String, OwnedValue>>,
    >,
> {
    Ok(fdo::ObjectManagerProxy::builder(conn)
        .destination(BLUEZ)?
        .path("/")?
        .build()
        .await?
        .get_managed_objects()
        .await?)
}

pub async fn scan_beans(
    conn: &zbus::Connection,
    scan_timeout: Duration,
    target_adv_mac: Option<&str>,
) -> Result<Vec<DiscoveredBean>> {
    let objects = managed(conn).await?;
    let adapter_path = objects
        .iter()
        .find_map(|(path, interfaces)| interfaces.contains_key(ADAPTER1).then(|| path.to_string()))
        .context("no BlueZ adapter found")?;
    let adapter = zbus::Proxy::new(conn, BLUEZ, adapter_path.as_str(), ADAPTER1).await?;
    for (path, interfaces) in &objects {
        let Some(properties) = interfaces.get(DEVICE1) else {
            continue;
        };
        let name = properties
            .get("Name")
            .and_then(owned_string)
            .unwrap_or_default();
        let matches = name.to_ascii_lowercase().contains("soundcore")
            || properties
                .get("UUIDs")
                .and_then(owned_strings)
                .unwrap_or_default()
                .iter()
                .any(|uuid| uuid.to_ascii_lowercase().contains("f5da"));
        let connected = properties
            .get("Connected")
            .and_then(|v| bool::try_from(v.clone()).ok())
            == Some(true);
        if matches && !connected {
            let _ = adapter.call_method("RemoveDevice", &(path,)).await;
        }
    }
    let mut filter = HashMap::new();
    filter.insert("Transport", Value::from("le"));
    let _ = adapter.call_method("SetDiscoveryFilter", &(filter,)).await;
    if let Err(error) = adapter.call_method("StartDiscovery", &()).await {
        if error.to_string().contains("NotReady") {
            return Err(anyhow!("Bluetooth adapter is powered off (enable Bluetooth or run `bluetoothctl power on`)"));
        }
        if !error
            .to_string()
            .to_ascii_lowercase()
            .contains("inprogress")
        {
            return Err(error.into());
        }
    }

    let deadline = tokio::time::Instant::now() + scan_timeout;
    let mut result = Vec::new();
    loop {
        let objects = managed(conn).await?;
        result.clear();
        for (path, interfaces) in objects {
            let Some(properties) = interfaces.get(DEVICE1) else {
                continue;
            };
            let Some(address) = properties.get("Address").and_then(owned_string) else {
                continue;
            };
            let name = properties
                .get("Name")
                .and_then(owned_string)
                .unwrap_or_default();
            let connected = properties
                .get("Connected")
                .and_then(|v| bool::try_from(v.clone()).ok())
                == Some(true);
            let rssi = match properties.get("RSSI").and_then(owned_i16) {
                Some(r) => r,
                None if connected => 0,
                None => continue,
            };
            let uuids = properties
                .get("UUIDs")
                .and_then(owned_strings)
                .unwrap_or_default();
            let service_match = uuids.iter().any(|uuid| {
                let uuid = uuid.to_ascii_lowercase();
                uuid == protocol::SERVICE_UUID || uuid.contains("f5da")
            });
            if !service_match && !name.to_ascii_lowercase().contains("soundcore") {
                continue;
            }
            let (adv_mac, bound) = properties
                .get("ManufacturerData")
                .and_then(|data| {
                    let map: HashMap<u16, OwnedValue> = data.clone().try_into().ok()?;
                    map.into_iter().next().and_then(|(company, value)| {
                        owned_manufacturer(&value)
                            .map(|bytes| protocol::parse_adv_mac_and_bound(company, &bytes))
                    })
                })
                .unwrap_or((None, None));
            let bean = DiscoveredBean {
                object_path: path.to_string(),
                adapter_path: adapter_path.clone(),
                address,
                name,
                rssi,
                adv_mac,
                bound,
                service_match,
            };
            result.push(bean);
        }
        result.sort_by_key(|bean| (!bean.service_match, -bean.rssi));
        if let Some(target) = target_adv_mac {
            if result.iter().any(|bean| {
                bean.adv_mac
                    .as_deref()
                    .is_some_and(|mac| mac.eq_ignore_ascii_case(target))
            }) {
                return Ok(result);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(result);
        }
        sleep(Duration::from_millis(250)).await;
    }
}

pub async fn stop_discovery(conn: &zbus::Connection, adapter_path: &str) -> Result<()> {
    let proxy = zbus::Proxy::new(conn, BLUEZ, adapter_path, ADAPTER1).await?;
    let _ = proxy.call_method("StopDiscovery", &()).await;
    Ok(())
}

type Waiter = (
    u64,
    Box<dyn Fn(&Packet) -> bool + Send>,
    oneshot::Sender<Packet>,
);
struct LinkInner {
    conn: zbus::Connection,
    object_path: String,
    notify_path: String,
    write_path: String,
    chunk_size: usize,
    write_without_response: bool,
    packets: broadcast::Sender<Packet>,
    disconnect: watch::Sender<bool>,
    waiters: Mutex<Vec<Waiter>>,
    next_waiter_id: AtomicU64,
    listener: Mutex<Option<tokio::task::JoinHandle<()>>>,
}
#[derive(Clone)]
pub struct D3200Link {
    inner: Arc<LinkInner>,
}

async fn prop<T>(conn: &zbus::Connection, path: &str, interface: &str, name: &str) -> Result<T>
where
    T: TryFrom<OwnedValue>,
    <T as TryFrom<OwnedValue>>::Error: std::fmt::Display,
{
    let proxy = fdo::PropertiesProxy::builder(conn)
        .destination(BLUEZ)?
        .path(path)?
        .build()
        .await?;
    let value = proxy.get(interface.try_into()?, name).await?;
    value
        .try_into()
        .map_err(|error| anyhow!("property {name}: {error}"))
}

impl D3200Link {
    pub async fn connect(
        conn: &zbus::Connection,
        object_path: &str,
        adapter_path: &str,
    ) -> Result<Self> {
        let device = zbus::Proxy::new(conn, BLUEZ, object_path, DEVICE1).await?;
        timeout(Duration::from_secs(15), async {
            stop_discovery(conn, adapter_path).await?;
            sleep(Duration::from_millis(120)).await;
            device
                .call_method("Connect", &())
                .await
                .map(|_| ())
                .map_err(anyhow::Error::from)
        })
        .await??;
        let until = tokio::time::Instant::now() + Duration::from_secs(12);
        while !prop::<bool>(conn, object_path, DEVICE1, "ServicesResolved")
            .await
            .unwrap_or(false)
        {
            if tokio::time::Instant::now() >= until {
                anyhow::bail!("GATT services were not resolved")
            }
            sleep(Duration::from_millis(150)).await;
        }
        let objects = managed(conn).await?;
        let mut write_path = None;
        let mut notify_path = None;
        for (path, interfaces) in objects {
            if !path.as_str().starts_with(object_path) {
                continue;
            }
            let Some(properties) = interfaces.get(GATT) else {
                continue;
            };
            let Some(uuid) = properties.get("UUID").and_then(owned_string) else {
                continue;
            };
            match uuid.to_ascii_lowercase().as_str() {
                protocol::WRITE_UUID => write_path = Some(path.to_string()),
                protocol::NOTIFY_UUID => notify_path = Some(path.to_string()),
                _ => {}
            }
        }
        let write_path = write_path.context("write characteristic not found")?;
        let notify_path = notify_path.context("notify characteristic not found")?;
        let mtu = prop::<u16>(conn, &write_path, GATT, "MTU")
            .await
            .unwrap_or(23);
        let flags = prop::<Vec<String>>(conn, &write_path, GATT, "Flags")
            .await
            .unwrap_or_default();
        let chunk_size = usize::from(mtu.saturating_sub(3)).clamp(20, 244);
        let write_without_response = flags.iter().any(|flag| flag == "write-without-response");
        let (packets, _) = broadcast::channel(128);
        let (disconnect, _) = watch::channel(false);
        let inner = Arc::new(LinkInner {
            conn: conn.clone(),
            object_path: object_path.to_owned(),
            notify_path: notify_path.clone(),
            write_path,
            chunk_size,
            write_without_response,
            packets,
            disconnect,
            waiters: Mutex::new(Vec::new()),
            next_waiter_id: AtomicU64::new(1),
            listener: Mutex::new(None),
        });
        let listener_inner = Arc::clone(&inner);
        let (listener_ready, listener_started) = oneshot::channel();
        let task = tokio::spawn(async move {
            listener_task(listener_inner, listener_ready).await;
        });
        *inner.listener.lock().await = Some(task);
        if !listener_started
            .await
            .map_err(|_| anyhow!("packet listener stopped during startup"))?
        {
            anyhow::bail!("failed to subscribe to BlueZ property signals");
        }
        let notify = zbus::Proxy::new(conn, BLUEZ, notify_path.as_str(), GATT).await?;
        notify.call_method("StartNotify", &()).await?;
        Ok(Self { inner })
    }
    pub fn subscribe_packets(&self) -> broadcast::Receiver<Packet> {
        self.inner.packets.subscribe()
    }
    pub fn subscribe_disconnect(&self) -> watch::Receiver<bool> {
        self.inner.disconnect.subscribe()
    }
    pub fn is_connected(&self) -> bool {
        !*self.inner.disconnect.borrow()
    }
    pub async fn send(&self, frame: &[u8]) -> Result<()> {
        let proxy = zbus::Proxy::new(
            &self.inner.conn,
            BLUEZ,
            self.inner.write_path.as_str(),
            GATT,
        )
        .await?;
        let kind = if self.inner.write_without_response {
            "command"
        } else {
            "request"
        };
        let mut options = HashMap::new();
        options.insert("type", Value::from(kind));
        for chunk in frame.chunks(self.inner.chunk_size) {
            proxy
                .call_method("WriteValue", &(chunk.to_vec(), options.clone()))
                .await?;
        }
        Ok(())
    }
    pub async fn request<F>(&self, frame: &[u8], pred: F, wait_timeout: Duration) -> Result<Packet>
    where
        F: Fn(&Packet) -> bool + Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let id = self.inner.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        self.inner
            .waiters
            .lock()
            .await
            .push((id, Box::new(pred), sender));
        if let Err(error) = self.send(frame).await {
            self.remove_waiter(id).await;
            return Err(error);
        }
        match timeout(wait_timeout, receiver).await {
            Ok(Ok(packet)) => Ok(packet),
            Ok(Err(_)) => Err(anyhow!("packet listener stopped")),
            Err(_) => {
                self.remove_waiter(id).await;
                Err(anyhow!("request timed out"))
            }
        }
    }
    async fn remove_waiter(&self, id: u64) {
        self.inner
            .waiters
            .lock()
            .await
            .retain(|(waiter_id, _, _)| *waiter_id != id);
    }
    pub async fn disconnect(&self) {
        if let Ok(proxy) = zbus::Proxy::new(
            &self.inner.conn,
            BLUEZ,
            self.inner.notify_path.as_str(),
            GATT,
        )
        .await
        {
            let _ = proxy.call_method("StopNotify", &()).await;
        }
        if let Ok(proxy) = zbus::Proxy::new(
            &self.inner.conn,
            BLUEZ,
            self.inner.object_path.as_str(),
            DEVICE1,
        )
        .await
        {
            let _ = proxy.call_method("Disconnect", &()).await;
        }
        if let Some(task) = self.inner.listener.lock().await.take() {
            task.abort();
        }
        let _ = self.inner.disconnect.send(true);
    }
}

async fn listener_task(inner: Arc<LinkInner>, ready: oneshot::Sender<bool>) {
    let notify = match fdo::PropertiesProxy::builder(&inner.conn)
        .destination(BLUEZ)
        .and_then(|builder| builder.path(inner.notify_path.as_str()))
    {
        Ok(builder) => match builder.build().await {
            Ok(proxy) => proxy,
            Err(_) => {
                let _ = ready.send(false);
                return;
            }
        },
        Err(_) => {
            let _ = ready.send(false);
            return;
        }
    };
    let device = match fdo::PropertiesProxy::builder(&inner.conn)
        .destination(BLUEZ)
        .and_then(|builder| builder.path(inner.object_path.as_str()))
    {
        Ok(builder) => match builder.build().await {
            Ok(proxy) => proxy,
            Err(_) => {
                let _ = ready.send(false);
                return;
            }
        },
        Err(_) => {
            let _ = ready.send(false);
            return;
        }
    };
    let mut notify_stream = match notify.receive_properties_changed().await {
        Ok(stream) => stream,
        Err(_) => {
            let _ = ready.send(false);
            return;
        }
    };
    let mut device_stream = match device.receive_properties_changed().await {
        Ok(stream) => stream,
        Err(_) => {
            let _ = ready.send(false);
            return;
        }
    };
    let _ = ready.send(true);
    let mut assembler = FrameAssembler::default();
    loop {
        tokio::select! {
            signal = notify_stream.next() => {
                let Some(signal) = signal else { break };
                let Ok(args) = signal.args() else { continue };
                let Some(bytes) = args.changed_properties.get("Value").and_then(owned_bytes) else {
                    continue;
                };
                for packet in assembler.feed(&bytes) {
                    let _ = inner.packets.send(packet.clone());
                    let mut waiters = inner.waiters.lock().await;
                    let mut index = 0;
                    while index < waiters.len() {
                        if (waiters[index].1)(&packet) {
                            let (_, _, sender) = waiters.swap_remove(index);
                            let _ = sender.send(packet.clone());
                        } else {
                            index += 1;
                        }
                    }
                }
            }
            signal = device_stream.next() => {
                let Some(signal) = signal else { break };
                let Ok(args) = signal.args() else { continue };
                if args.changed_properties.get("Connected").and_then(|v| v.downcast_ref::<bool>().ok()) == Some(false) {
                    let _ = inner.disconnect.send(true);
                    break;
                }
            }
        }
    }
}

pub struct D3200Session {
    pub link: D3200Link,
    pub crypto: SessionCrypto,
    pub auth_code: Option<u8>,
    list_with_1a: bool,
}
impl D3200Session {
    pub async fn connect(conn: &zbus::Connection, path: &str, adapter: &str) -> Result<Self> {
        Ok(Self {
            link: D3200Link::connect(conn, path, adapter).await?,
            crypto: SessionCrypto::new(),
            auth_code: None,
            list_with_1a: false,
        })
    }
    pub async fn handshake(&mut self) -> Result<()> {
        let key = self.crypto.public_key.clone();
        let packet = self
            .link
            .request(
                &Cmd::encrypt_handshake(&key),
                |packet| packet.kind == 0x2e && packet.id == 1 && packet.raw.len() >= 106,
                Duration::from_secs(10),
            )
            .await?;
        self.crypto
            .complete(&packet.raw[9..74], &packet.raw[74..106])?;
        if let Some(credentials) = BindingCredentials::load_optional() {
            if let Some(email) = credentials.email.as_deref() {
                let _ = self
                    .link
                    .request(
                        &Cmd::account_email(email),
                        |packet| packet.kind == 0x0b && packet.id == 3,
                        Duration::from_secs(5),
                    )
                    .await;
            }
            let mut nonce = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
            let payload = credentials.make_auth_payload(chrono_like_now(), &nonce)?;
            let auth = self
                .link
                .request(
                    &Cmd::authenticate(&payload),
                    |packet| packet.kind == 0x0b && packet.id == 0x8b,
                    Duration::from_secs(5),
                )
                .await?;
            self.auth_code = auth.payload.first().copied();
            if self.auth_code == Some(0) {
                self.link
                    .request(
                        &protocol::Cmd::sync_time(chrono_like_now(), 0),
                        |packet| packet.kind == 1 && packet.id == 0xa6,
                        Duration::from_secs(5),
                    )
                    .await?;
            }
        }
        Ok(())
    }
    pub async fn device_info(&self) -> Result<Option<DeviceInfo>> {
        let packet = self
            .link
            .request(
                &Cmd::get_device_info(),
                |packet| packet.kind == 1 && packet.id == 1,
                Duration::from_secs(5),
            )
            .await?;
        Ok(DeviceInfo::parse(&packet.raw))
    }
    pub async fn list_files(&mut self) -> Result<Vec<RecordingFile>> {
        let use_1a = self.list_with_1a;
        let mut all_files = std::collections::HashMap::new();
        for page in 0..50u16 {
            let packet = self
                .link
                .request(
                    &Cmd::list_files(page, !use_1a),
                    |packet| (packet.kind == 0x1a || packet.kind == 0x1b) && packet.id == 0x0e,
                    Duration::from_secs(8),
                )
                .await?;
            match protocol::parse_file_list(packet.kind, &packet.payload) {
                FileListReply::Page {
                    declared_count,
                    files,
                } => {
                    self.list_with_1a = packet.kind == 0x1a;
                    for file in files {
                        all_files.insert(file.id, file);
                    }
                    if declared_count < 10 {
                        break;
                    }
                }
                FileListReply::EmptyFallbackCandidate => break,
                FileListReply::Refused(code) => anyhow::bail!("file listing refused: 0x{code:02X}"),
            }
        }
        let mut files: Vec<_> = all_files.into_values().collect();
        files.sort_by_key(|file| std::cmp::Reverse(file.id));
        Ok(files)
    }
    pub async fn start_recording(&self) -> Result<()> {
        command_ack(&self.link, Cmd::start_record()).await
    }
    pub async fn pause_recording(&self) -> Result<()> {
        command_ack(&self.link, Cmd::pause_record()).await
    }
    pub async fn stop_recording(&self) -> Result<()> {
        command_ack(&self.link, Cmd::stop_record()).await
    }
    pub async fn start_realtime_stream(&self, file_id: u32) -> Result<()> {
        self.link.send(&Cmd::transfer_file(file_id, 0, true)).await
    }
    pub async fn delete_file_safe(
        &mut self,
        file_id: u32,
        max_expected_seconds: f64,
    ) -> Result<bool> {
        anyhow::ensure!(
            self.device_info().await?.and_then(|info| info.recording) == Some(false),
            "refusing deletion while recording"
        );
        let file = self
            .list_files()
            .await?
            .into_iter()
            .find(|file| file.id == file_id)
            .context("recording not found")?;
        anyhow::ensure!(
            f64::from(file.duration_ms) / 1000.0 <= max_expected_seconds + 8.0,
            "recording exceeds safe deletion duration"
        );
        let packet = self
            .link
            .request(
                &Cmd::delete_file(file_id),
                |packet| packet.kind == 0x1a && packet.id == 0x10,
                Duration::from_secs(8),
            )
            .await?;
        Ok(packet.is_success())
    }
}

async fn command_ack(link: &D3200Link, frame: Vec<u8>) -> Result<()> {
    let kind = frame[5];
    let id = frame[6];
    let packet = link
        .request(
            &frame,
            move |packet| packet.kind == kind && packet.id == id,
            Duration::from_secs(5),
        )
        .await?;
    anyhow::ensure!(packet.is_success(), "device rejected command");
    Ok(())
}
fn chrono_like_now() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as u32)
        .unwrap_or(0)
}
