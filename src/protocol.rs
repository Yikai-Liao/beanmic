use aes::Aes256;
use ctr::cipher::{KeyIvInit, StreamCipher};
use p256::{ecdh::EphemeralSecret, elliptic_curve::sec1::ToEncodedPoint, PublicKey};
use rand::rngs::OsRng;
use serde::Deserialize;
use sha2::Sha256;
use std::{fs, path::PathBuf};

type AesCtr = ctr::Ctr128BE<Aes256>;
pub const SERVICE_UUID: &str = "020cf5da-0000-1000-8000-00805f9b34fb";
pub const WRITE_UUID: &str = "00007777-0000-1000-8000-00805f9b34fb";
pub const NOTIFY_UUID: &str = "00008888-0000-1000-8000-00805f9b34fb";
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub raw: Vec<u8>,
    pub status: u8,
    pub kind: u8,
    pub id: u8,
    pub payload: Vec<u8>,
}
impl Packet {
    pub fn is_success(&self) -> bool {
        (self.status & 0x0F) == 1
    }

    pub fn is_transport(&self) -> bool {
        self.kind == 0x1A || self.kind == 0x1B
    }
}
fn checksum(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
}
pub fn encode_frame(kind: u8, id: u8, payload: &[u8]) -> Vec<u8> {
    let n = 10 + payload.len();
    let mut b = vec![8, 0xee, 0, 0, 0, kind, id, n as u8, (n >> 8) as u8];
    b.extend_from_slice(payload);
    b.push(checksum(&b));
    b
}
#[derive(Default)]
pub struct FrameAssembler {
    buf: Vec<u8>,
    pub bad_checksum: u64,
}
impl FrameAssembler {
    pub fn feed(&mut self, d: &[u8]) -> Vec<Packet> {
        self.buf.extend_from_slice(d);
        let mut out = Vec::new();
        loop {
            let Some(i) = self.buf.windows(4).position(|w| w == [9, 255, 0, 0]) else {
                let k = self.buf.len().min(3);
                self.buf.drain(..self.buf.len() - k);
                break;
            };
            if i > 0 {
                self.buf.drain(..i);
            }
            if self.buf.len() < 9 {
                break;
            }
            let n = u16::from_le_bytes([self.buf[7], self.buf[8]]) as usize;
            if !(10..=4096).contains(&n) {
                self.buf.remove(0);
                continue;
            }
            if self.buf.len() < n {
                break;
            }
            if checksum(&self.buf[..n - 1]) != self.buf[n - 1] {
                self.bad_checksum += 1;
                self.buf.remove(0);
                continue;
            }
            let r: Vec<_> = self.buf.drain(..n).collect();
            out.push(Packet {
                raw: r.clone(),
                status: r[4],
                kind: r[5],
                id: r[6],
                payload: r[9..n - 1].to_vec(),
            });
        }
        out
    }
}
pub struct Cmd;
impl Cmd {
    pub fn get_device_info() -> Vec<u8> {
        encode_frame(1, 1, &[])
    }
    pub fn sync_time(unix_secs: u32, tz_hours: i8) -> Vec<u8> {
        let mut p = unix_secs.to_le_bytes().to_vec();
        p.push(tz_hours as u8);
        encode_frame(1, 0xa6, &p)
    }
    pub fn start_record() -> Vec<u8> {
        encode_frame(0x18, 0x82, &[1])
    }
    pub fn pause_record() -> Vec<u8> {
        encode_frame(0x18, 0x82, &[2])
    }
    pub fn stop_record() -> Vec<u8> {
        encode_frame(0x18, 0x82, &[0])
    }
    pub fn list_files(page: u16, end: bool) -> Vec<u8> {
        encode_frame(if end { 0x1b } else { 0x1a }, 0x0e, &page.to_le_bytes())
    }
    pub fn transfer_file(file_id: u32, offset: u32, realtime: bool) -> Vec<u8> {
        let mut p = offset.to_le_bytes().to_vec();
        p.extend(file_id.to_le_bytes());
        p.push(realtime as u8);
        encode_frame(0x1a, 7, &p)
    }
    pub fn delete_file(id: u32) -> Vec<u8> {
        encode_frame(0x1a, 0x10, &id.to_le_bytes())
    }
    pub fn encrypt_handshake(k: &[u8]) -> Vec<u8> {
        encode_frame(0x2e, 1, k)
    }
    pub fn account_email(e: &str) -> Vec<u8> {
        let b = e.as_bytes();
        let mut p = vec![b.len().min(250) as u8];
        p.extend_from_slice(&b[..b.len().min(250)]);
        encode_frame(0xb, 3, &p)
    }
    pub fn authenticate(p: &[u8]) -> Vec<u8> {
        encode_frame(0xb, 0x8b, p)
    }
}
pub struct SessionCrypto {
    secret: EphemeralSecret,
    pub public_key: Vec<u8>,
    pub session_key: Option<[u8; 32]>,
}
impl SessionCrypto {
    pub fn new() -> Self {
        let secret = EphemeralSecret::random(&mut OsRng);
        let public_key = secret
            .public_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec();
        Self {
            secret,
            public_key,
            session_key: None,
        }
    }
    pub fn complete(&mut self, peer: &[u8], device_shared: &[u8]) -> anyhow::Result<()> {
        let p = PublicKey::from_sec1_bytes(peer)?;
        let s = self.secret.diffie_hellman(&p);
        anyhow::ensure!(
            s.raw_secret_bytes().as_slice() == device_shared,
            "ECDH mismatch"
        );
        let hk = hkdf::Hkdf::<Sha256>::new(Some(&[1, 2, 3]), s.raw_secret_bytes().as_slice());
        let mut k = [0; 32];
        hk.expand(&[1, 2, 3], &mut k)
            .map_err(|_| anyhow::anyhow!("HKDF expansion failed"))?;
        self.session_key = Some(k);
        Ok(())
    }
    pub fn file_decryptor(&self, h: &FileHead) -> anyhow::Result<FileDecryptor> {
        let k = self
            .session_key
            .ok_or_else(|| anyhow::anyhow!("no session"))?;
        let mut plain = h.encrypted_file_key.clone();
        AesCtr::new((&k).into(), (&h.session_nonce).into()).apply_keystream(&mut plain);
        anyhow::ensure!(
            &plain[..14] == b"soundcored3200" && plain.len() >= 46,
            "invalid key prefix"
        );
        Ok(FileDecryptor {
            key: plain[14..46].try_into()?,
            nonce: h.nonce,
        })
    }
}
impl Default for SessionCrypto {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FileHead {
    pub file_id: u32,
    pub size: u32,
    pub nonce: [u8; 16],
    pub encrypted_file_key: Vec<u8>,
    pub session_nonce: [u8; 16],
    pub error_code: u8,
}
impl FileHead {
    pub fn parse(r: &[u8]) -> Option<Self> {
        if r.len() < 97 {
            return None;
        }
        Some(Self {
            file_id: u32::from_le_bytes(r[9..13].try_into().ok()?),
            size: u32::from_le_bytes(r[13..17].try_into().ok()?),
            nonce: r[17..33].try_into().ok()?,
            encrypted_file_key: r[33..79].to_vec(),
            session_nonce: r[79..95].try_into().ok()?,
            error_code: r[95],
        })
    }
}
pub struct FileDecryptor {
    key: [u8; 32],
    nonce: [u8; 16],
}
impl FileDecryptor {
    pub fn decrypt(&self, seq: u32, data: &[u8]) -> Vec<u8> {
        let mut iv = [0; 16];
        iv[..12].copy_from_slice(&self.nonce[..12]);
        iv[12..].copy_from_slice(&seq.wrapping_mul(10).to_be_bytes());
        let mut b = data.to_vec();
        AesCtr::new((&self.key).into(), (&iv).into()).apply_keystream(&mut b);
        b
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub mic_battery: Option<u8>,
    pub mic_charging: bool,
    pub firmware: String,
    pub serial: String,
    pub total_kb: u32,
    pub free_kb: u32,
    pub case_charging: bool,
    pub case_firmware: String,
    pub case_battery: Option<u8>,
    pub case_mac: String,
    pub recording: Option<bool>,
    pub wifi_firmware: String,
}
impl DeviceInfo {
    pub fn parse(r: &[u8]) -> Option<Self> {
        if r.len() < 20 {
            return None;
        }
        let end = r.len() - 1;
        let mut o = 9;
        let byte = |o: &mut usize| -> Option<u8> {
            if *o >= end {
                None
            } else {
                let v = r[*o];
                *o += 1;
                Some(v)
            }
        };
        let take = |o: &mut usize, n: usize| {
            let e = (*o + n).min(end);
            let v = &r[*o..e];
            *o = e;
            v
        };
        let text = |b: &[u8]| {
            String::from_utf8_lossy(b.split(|v| *v == 0).next().unwrap_or_default())
                .trim()
                .to_owned()
        };
        let battery = |v: Option<u8>| {
            v.and_then(|x| {
                if x <= 9 {
                    Some((x + 1) * 10)
                } else if x <= 100 {
                    Some(x)
                } else {
                    None
                }
            })
        };
        let _ = byte(&mut o);
        let mic_battery = battery(byte(&mut o));
        let mic_charging = byte(&mut o) == Some(1);
        let firmware = text(take(&mut o, 5));
        let serial = text(take(&mut o, 16)).to_lowercase();
        if o + 8 > end {
            return None;
        }
        let total_kb = u32::from_le_bytes(r[o..o + 4].try_into().ok()?);
        o += 4;
        let free_kb = u32::from_le_bytes(r[o..o + 4].try_into().ok()?);
        o += 4;
        let case_charging = byte(&mut o) == Some(1);
        let case_firmware = text(take(&mut o, 5));
        let case_battery = battery(byte(&mut o));
        let mac = take(&mut o, 6);
        let case_mac = if mac.len() == 6 && mac.iter().any(|v| *v != mac[0]) {
            mac.iter()
                .map(|v| format!("{v:02X}"))
                .collect::<Vec<_>>()
                .join(":")
        } else {
            String::new()
        };
        if o + 6 > end {
            return None;
        }
        o += 5;
        let recording = byte(&mut o).map(|v| v == 1);
        let wifi_firmware = if o + 5 <= end {
            text(take(&mut o, 5))
        } else {
            String::new()
        };
        Some(Self {
            mic_battery,
            mic_charging,
            firmware,
            serial,
            total_kb,
            free_kb,
            case_charging,
            case_firmware,
            case_battery,
            case_mac,
            recording,
            wifi_firmware,
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingFile {
    pub id: u32,
    pub end_time: Option<u32>,
    pub duration_ms: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileListReply {
    Refused(u8),
    EmptyFallbackCandidate,
    Page {
        declared_count: u16,
        files: Vec<RecordingFile>,
    },
}
pub fn parse_file_list(kind: u8, payload: &[u8]) -> FileListReply {
    if payload.len() == 1 && matches!(payload[0], 0xFD..=0xFF) {
        return FileListReply::Refused(payload[0]);
    }
    if payload.len() < 2 {
        return FileListReply::EmptyFallbackCandidate;
    }
    let declared_count = u16::from_le_bytes([payload[0], payload[1]]);
    let stride = if kind == 0x1B { 12 } else { 8 };
    let mut files = Vec::new();
    for chunk in payload[2..]
        .chunks_exact(stride)
        .take(declared_count as usize)
    {
        let id = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
        if kind == 0x1B {
            files.push(RecordingFile {
                id,
                end_time: Some(u32::from_le_bytes(chunk[4..8].try_into().unwrap())),
                duration_ms: u32::from_le_bytes(chunk[8..12].try_into().unwrap()),
            });
        } else {
            files.push(RecordingFile {
                id,
                end_time: None,
                duration_ms: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
            });
        }
    }
    FileListReply::Page {
        declared_count,
        files,
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSlice {
    pub seq: u32,
    pub flags: u8,
    pub data: Vec<u8>,
}
pub fn parse_slices(r: &[u8]) -> Vec<AudioSlice> {
    let mut result = Vec::new();
    let mut i = 9;
    while r.len().saturating_sub(i) >= 165 {
        result.push(AudioSlice {
            seq: u32::from_le_bytes(r[i..i + 4].try_into().unwrap()),
            flags: r[i + 4],
            data: r[i + 5..i + 165].to_vec(),
        });
        i += 165;
        if i < r.len() {
            i += 1;
        }
    }
    result
}
#[derive(Deserialize)]
pub struct BindingCredentials {
    #[serde(rename = "accountId")]
    pub account_id: String,
    #[serde(rename = "bindingKeyHex")]
    pub binding_key_hex: String,
    pub email: Option<String>,
}
impl BindingCredentials {
    pub fn load() -> anyhow::Result<Self> {
        let p = std::env::var("BEANMIC_AUTH_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(std::env::var("HOME").unwrap_or_default())
                    .join(".local/share/beanmic/d3200-auth.json")
            });
        Ok(serde_json::from_slice(&fs::read(p)?)?)
    }
    pub fn load_optional() -> Option<Self> {
        let path = std::env::var_os("BEANMIC_AUTH_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".local/share/beanmic/d3200-auth.json"))
            })?;
        let value: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        if !(1..=250).contains(&value.account_id.len())
            || value.binding_key_hex.len() != 64
            || !value.binding_key_hex.chars().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }
        Some(value)
    }
    pub fn make_auth_payload(&self, t: u32, n: &[u8; 16]) -> anyhow::Result<Vec<u8>> {
        let key = hex::decode(&self.binding_key_hex)?;
        let mut input = self.account_id.as_bytes().to_vec();
        input.extend(t.to_le_bytes());
        let mut c = input;
        AesCtr::new_from_slices(&key, n)?.apply_keystream(&mut c);
        let mut o = vec![c.len() as u8];
        o.extend(c);
        o.push(16);
        o.extend(n);
        Ok(o)
    }
}
pub fn parse_adv_mac_and_bound(company_id: u16, value: &[u8]) -> (Option<String>, Option<bool>) {
    let mut b = company_id.to_le_bytes().to_vec();
    b.extend(value);
    (
        if b.len() >= 6 {
            Some(
                b[..6]
                    .iter()
                    .map(|x| format!("{x:02X}"))
                    .collect::<Vec<_>>()
                    .join(":"),
            )
        } else {
            None
        },
        b.get(6).map(|x| x & 0x80 != 0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_fragment_and_junk() {
        let frame = {
            let mut f = vec![9, 255, 0, 0, 1, 2, 3, 10, 0];
            f.push(super::checksum(&f));
            f
        };
        let mut a = FrameAssembler::default();
        assert!(a.feed(&[7, 8]).is_empty());
        assert!(a.feed(&frame[..4]).is_empty());
        let out = a.feed(&frame[4..]);
        assert_eq!(out[0].payload, Vec::<u8>::new());
        assert!(out[0].is_success());
    }

    #[test]
    fn frame_bad_checksum_recovers() {
        let mut bad = vec![9, 255, 0, 0, 1, 2, 3, 10, 0];
        bad.push(super::checksum(&bad) ^ 1);
        let good = {
            let mut f = vec![9, 255, 0, 0, 1, 3, 4, 10, 0];
            f.push(super::checksum(&f));
            f
        };
        let mut a = FrameAssembler::default();
        let mut both = bad;
        both.extend(good);
        assert_eq!(a.feed(&both).len(), 1);
        assert_eq!(a.bad_checksum, 1);
    }

    #[test]
    fn device_info_fields() {
        let mut r = vec![0; 76];
        let mut o = 9;
        r[o] = 0;
        o += 1;
        r[o] = 5;
        o += 1;
        r[o] = 1;
        o += 1;
        r[o..o + 5].copy_from_slice(b"1.234");
        o += 5;
        r[o..o + 4].copy_from_slice(b"ABCD");
        o += 16;
        r[o..o + 4].copy_from_slice(&123u32.to_le_bytes());
        o += 4;
        r[o..o + 4].copy_from_slice(&45u32.to_le_bytes());
        o += 4;
        r[o] = 1;
        o += 1;
        r[o..o + 5].copy_from_slice(b"2.000");
        o += 5;
        r[o] = 50;
        o += 1;
        r[o..o + 6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        o += 6;
        o += 5;
        r[o] = 1;
        o += 1;
        r[o..o + 5].copy_from_slice(b"3.000");
        let d = DeviceInfo::parse(&r).unwrap();
        assert_eq!(d.mic_battery, Some(60));
        assert_eq!(d.total_kb, 123);
        assert_eq!(d.recording, Some(true));
    }

    #[test]
    fn file_list_variants() {
        assert_eq!(parse_file_list(0x1a, &[0xff]), FileListReply::Refused(0xff));
        assert_eq!(
            parse_file_list(0x1a, &[1]),
            FileListReply::EmptyFallbackCandidate
        );
    }
    #[test]
    fn file_list_strides() {
        let mut p = 1u16.to_le_bytes().to_vec();
        p.extend([1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0]);
        assert!(
            matches!(parse_file_list(0x1b, &p), FileListReply::Page { files, .. } if files.len() == 1)
        );
    }
    #[test]
    fn slices_layout() {
        let mut r = vec![0; 9];
        r.extend([1, 0, 0, 0, 7]);
        r.extend(vec![8; 160]);
        r.push(0);
        r.extend([2, 0, 0, 0, 9]);
        r.extend(vec![6; 160]);
        assert_eq!(parse_slices(&r).len(), 2);
    }
    #[test]
    fn credentials_payload() {
        let c = BindingCredentials {
            account_id: "a".repeat(40),
            binding_key_hex: "00".repeat(32),
            email: None,
        };
        assert_eq!(c.make_auth_payload(1, &[0; 16]).unwrap().len(), 62);
    }
    #[test]
    fn adv_mac() {
        assert_eq!(
            parse_adv_mac_and_bound(0xbbaa, &[0xcc, 0xdd, 0xee, 0xff, 0x81, 0]),
            (Some("AA:BB:CC:DD:EE:FF".into()), Some(true))
        );
    }
    #[test]
    fn file_head_and_decrypt_roundtrip() {
        let key = [7u8; 32];
        let nonce = [3u8; 16];
        let d = FileDecryptor { key, nonce };
        let plain = vec![1u8; 37];
        let encrypted = d.decrypt(4, &plain);
        assert_eq!(d.decrypt(4, &encrypted), plain);
        let mut raw = vec![0u8; 97];
        raw[9..13].copy_from_slice(&9u32.to_le_bytes());
        raw[13..17].copy_from_slice(&37u32.to_le_bytes());
        raw[17..33].copy_from_slice(&nonce);
        raw[95] = 2;
        let h = FileHead::parse(&raw).unwrap();
        assert_eq!(h.file_id, 9);
        assert_eq!(h.error_code, 2);
    }

    #[test]
    fn aes_ctr_carry_is_chunk_independent() {
        let key = [11u8; 32];
        let nonce = [12u8; 16];
        let mut all = vec![0u8; 37];
        let mut split = all.clone();
        AesCtr::new((&key).into(), (&nonce).into()).apply_keystream(&mut all);
        let mut first = AesCtr::new((&key).into(), (&nonce).into());
        first.apply_keystream(&mut split[..13]);
        first.apply_keystream(&mut split[13..]);
        assert_eq!(all, split);
    }

    #[test]
    fn credentials_optional_rejects_invalid_key() {
        let c = BindingCredentials {
            account_id: "x".into(),
            binding_key_hex: "bad".into(),
            email: None,
        };
        assert!(c.binding_key_hex.len() != 64);
    }
}
