use ksni::{
    menu::{CheckmarkItem, MenuItem, StandardItem},
    Category, Icon, ToolTip, Tray, TrayMethods,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrayState {
    pub connected: bool,
    pub streaming: bool,
    pub conn_label: String,
    pub firmware: String,
    pub mic_battery: Option<u8>,
    pub mic_charging: bool,
    pub case_battery: Option<u8>,
    pub always_on: bool,
    pub auto_delete: bool,
    pub auto_wake: bool,
    pub is_default_mic: bool,
    pub source_name: String,
}

#[derive(Clone, Copy, Debug)]
pub enum TrayAction {
    ToggleRecording,
    ToggleAlwaysOn,
    ToggleAutoDelete,
    ToggleAutoWake,
    ToggleDefaultMic,
    Reconnect,
    Quit,
}

pub fn render_circle_icon(r: u8, g: u8, b: u8) -> Vec<Icon> {
    let size = 24i32;
    let center = (size as f32 - 1.0) / 2.0;
    let radius = 10.5f32;
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let distance = ((x as f32 - center).powi(2) + (y as f32 - center).powi(2)).sqrt();
            let alpha = ((radius + 0.75 - distance) * 255.0).clamp(0.0, 255.0) as u8;
            data.extend([alpha, r, g, b]);
        }
    }
    vec![Icon {
        width: size,
        height: size,
        data,
    }]
}

pub struct BeanMicTray {
    state: TrayState,
    tx: UnboundedSender<TrayAction>,
}

impl BeanMicTray {
    fn send(tx: &UnboundedSender<TrayAction>, action: TrayAction) {
        let _ = tx.send(action);
    }

    fn battery_summary(&self) -> String {
        let mic = self
            .state
            .mic_battery
            .map(|value| format!("豆子 {value}%"))
            .unwrap_or_else(|| "豆子 --".to_string());
        let case_battery = self
            .state
            .case_battery
            .map(|value| format!("盒子 {value}%"))
            .unwrap_or_else(|| "盒子 --".to_string());
        format!("{mic} | {case_battery} | 固件 {}", self.state.firmware)
    }
}

impl Tray for BeanMicTray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "beanmic".to_string()
    }

    fn title(&self) -> String {
        "BeanMic (soundcore Work)".to_string()
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        if self.state.streaming {
            render_circle_icon(239, 68, 68)
        } else if self.state.connected {
            render_circle_icon(34, 197, 94)
        } else {
            render_circle_icon(156, 163, 175)
        }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.title(),
            description: format!(
                "{}\n{}\n{}",
                self.state.conn_label,
                self.battery_summary(),
                if self.state.source_name.is_empty() {
                    "未选择音频源"
                } else {
                    self.state.source_name.as_str()
                }
            ),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let tx = self.tx.clone();
        let recording_label = if self.state.streaming {
            "停止收音"
        } else {
            "开始收音"
        };
        vec![
            MenuItem::Standard(StandardItem {
                label: format!("状态: {}", self.state.conn_label),
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: self.battery_summary(),
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: recording_label.to_string(),
                enabled: self.state.connected,
                activate: Box::new(move |_| Self::send(&tx, TrayAction::ToggleRecording)),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: "常驻外置麦模式".to_string(),
                checked: self.state.always_on,
                activate: Box::new({
                    let tx = self.tx.clone();
                    move |_| Self::send(&tx, TrayAction::ToggleAlwaysOn)
                }),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: "自动清理临时录音".to_string(),
                checked: self.state.auto_delete,
                activate: Box::new({
                    let tx = self.tx.clone();
                    move |_| Self::send(&tx, TrayAction::ToggleAutoDelete)
                }),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: "自动按需唤醒（应用开麦时启动）".to_string(),
                checked: self.state.auto_wake,
                activate: Box::new({
                    let tx = self.tx.clone();
                    move |_| Self::send(&tx, TrayAction::ToggleAutoWake)
                }),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: "设为系统默认麦克风".to_string(),
                checked: self.state.is_default_mic,
                activate: Box::new({
                    let tx = self.tx.clone();
                    move |_| Self::send(&tx, TrayAction::ToggleDefaultMic)
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "重新连接".to_string(),
                activate: Box::new({
                    let tx = self.tx.clone();
                    move |_| Self::send(&tx, TrayAction::Reconnect)
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "退出".to_string(),
                activate: Box::new({
                    let tx = self.tx.clone();
                    move |_| Self::send(&tx, TrayAction::Quit)
                }),
                ..Default::default()
            }),
        ]
    }
}

pub struct TrayHandle {
    handle: ksni::Handle<BeanMicTray>,
}

impl TrayHandle {
    pub async fn spawn(state: TrayState, tx: UnboundedSender<TrayAction>) -> Option<Self> {
        let handle = (BeanMicTray { state, tx }).spawn().await.ok()?;
        Some(Self { handle })
    }

    pub async fn update(&self, state: TrayState) {
        self.handle
            .update(move |tray| {
                tray.state = state;
            })
            .await;
    }

    pub async fn shutdown(self) {
        self.handle.shutdown().await;
    }
}
