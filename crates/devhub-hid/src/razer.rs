//! Razer Naga V2 HyperSpeed (1532:00B4) — 90B feature report プロトコル。
//!
//! 出典: OpenRazer の 90 バイト構造 + この機種 (2.4G ドングル経由) の実機検証。
//!
//! 実機で確認済み:
//! - 設定は interface 0 (usage 0001/0002) の feature report (report ID 0, 91B) だけが受ける
//! - transaction id = 0x1F
//! - ファームウェア版 (00/81)、電池 (07/80)、DPI の読み書き (04/85, 04/05)、
//!   ポーリング (00/85, 00/05)、サイドボタン (02/8C 読み, 02/0C 書き)
//! - DPI・ポーリング・サイドボタンは電源の入れ直し後も保持される
//! - 上面ボタン (0x0B/0x0C/0x34/0x35) の物理位置 (目印の文字を割り当てて押して確認)
//!
//! 未検証 (verified=false の理由):
//! - DPI ステージの書き込み (04/06) と複数ステージ
//! - 修飾キー付き割り当て、無効化、マウスボタン割り当て
//! - 電池残量の正確さ、ファームウェア版が本体かドングルか
//!
//! この機種に RGB ライティングは無い。Hypershift 層 (層1) はアプリでは触らない。
//! ボタンのスロット: 0..7 = 上面 (左・右・ホイール・チルト左右・左側ボタン前/後ろ)、7..19 = 親指パネル 12 個。
//!
//! 90B 構造 (report ID 0 を先頭に付けた 91B): [0]=ID [1]=状態 [2]=tid [3..4]=残パケット
//! [5]=プロトコル [6]=データ長 [7]=class [8]=cmd [9..88]=引数 [89]=XOR(3..89) [90]=予約。

use devhub_core::backend::*;
use devhub_core::model::*;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

const TID: u8 = 0x1F;
const ST_BUSY: u8 = 0x01;
const ST_OK: u8 = 0x02;
const ST_TIMEOUT: u8 = 0x04;
const ST_UNSUPPORTED: u8 = 0x05;

/// 上面のボタン (スロット 0..7)。ID と物理位置は実機で確認済み:
/// 0x0B = 上面の左上、0x0C = その手前 (手のひら側)、0x34 = ホイール左チルト、0x35 = 右チルト。
const TOP_BUTTONS: [(u8, &str); 7] = [
    (0x01, "左クリック"),
    (0x02, "右クリック"),
    (0x03, "ホイールクリック"),
    (0x34, "ホイール左チルト"),
    (0x35, "ホイール右チルト"),
    (0x0B, "左側ボタン (前)"),
    (0x0C, "左側ボタン (後ろ)"),
];
/// 親指パネルのサイドボタン (スロット 7..19)。ID は 0x40 .. 0x4B。
const SIDE_COUNT: usize = 12;
const SIDE_FIRST_ID: u8 = 0x40;
const SLOT_COUNT: usize = TOP_BUTTONS.len() + SIDE_COUNT;

/// スロット番号 → ボタン ID。
fn button_id(slot: usize) -> Option<u8> {
    if slot < TOP_BUTTONS.len() {
        Some(TOP_BUTTONS[slot].0)
    } else if slot < SLOT_COUNT {
        Some(SIDE_FIRST_ID + (slot - TOP_BUTTONS.len()) as u8)
    } else {
        None
    }
}
const MAX_STAGES: usize = 5;
const DPI_MIN: u32 = 100;
const DPI_MAX: u32 = 30000;

pub struct RazerDriver {
    dev: Mutex<hidapi::HidDevice>,
    info: Mutex<DeviceInfo>,
    caps: Capabilities,
}

pub fn open(dev: hidapi::HidDevice, info: DeviceInfo) -> HubResult<RazerDriver> {
    Ok(RazerDriver {
        dev: Mutex::new(dev),
        info: Mutex::new(info),
        caps: build_caps(),
    })
}

/// 命令フレーム (report ID 0 込みの 91B) を組み立てる。
fn build(class: u8, id: u8, size: u8, args: &[u8]) -> [u8; 91] {
    let mut r = [0u8; 90];
    r[1] = TID;
    r[5] = size;
    r[6] = class;
    r[7] = id;
    let n = args.len().min(80);
    r[8..8 + n].copy_from_slice(&args[..n]);
    r[88] = r[2..88].iter().fold(0u8, |a, b| a ^ b);
    let mut out = [0u8; 91];
    out[1..].copy_from_slice(&r);
    out
}

// ==================================================================== ボタン記録

/// 10B のボタン記録 `[1, id, 層, 種別, 長さ, 引数…]` → ButtonAction。
fn decode(rec: &[u8]) -> ButtonAction {
    let cat = rec[3];
    let len = (rec[4] as usize).min(5);
    let p = &rec[5..5 + len];
    match (cat, len) {
        (0, 0) => ButtonAction::Disabled,
        (2, 2) => ButtonAction::Key(KeyStroke {
            mods: p[0],
            usage: p[1] as u16,
        }),
        (1, 1) => match p[0] {
            1 => ButtonAction::Mouse(MouseFn::Left),
            2 => ButtonAction::Mouse(MouseFn::Right),
            3 => ButtonAction::Mouse(MouseFn::Middle),
            4 => ButtonAction::Mouse(MouseFn::Back),
            5 => ButtonAction::Mouse(MouseFn::Forward),
            _ => ButtonAction::Unsupported {
                ty: cat,
                params: p.to_vec(),
            },
        },
        _ => ButtonAction::Unsupported {
            ty: cat,
            params: p.to_vec(),
        },
    }
}

/// ButtonAction → 10B のボタン記録 (層は常に 0 = 通常層)。
fn encode(id: u8, action: &ButtonAction) -> HubResult<[u8; 10]> {
    let mut rec = [0u8; 10];
    rec[0] = 1;
    rec[1] = id;
    match action {
        ButtonAction::Disabled => {}
        ButtonAction::Key(k) => {
            if k.usage > 0xFF {
                return Err(HubError::Invalid("このキーは割り当てできません".into()));
            }
            rec[3] = 2;
            rec[4] = 2;
            rec[5] = k.mods;
            rec[6] = k.usage as u8;
        }
        ButtonAction::Mouse(m) => {
            let n = match m {
                MouseFn::Left => 1,
                MouseFn::Right => 2,
                MouseFn::Middle => 3,
                MouseFn::Back => 4,
                MouseFn::Forward => 5,
                _ => return Err(HubError::Unsupported("このマウス動作")),
            };
            rec[3] = 1;
            rec[4] = 1;
            rec[5] = n;
        }
        ButtonAction::Unsupported { ty, params } => {
            let n = params.len().min(5);
            rec[3] = *ty;
            rec[4] = n as u8;
            rec[5..5 + n].copy_from_slice(&params[..n]);
        }
        _ => return Err(HubError::Unsupported("この割り当て")),
    }
    Ok(rec)
}

// ==================================================================== 通信

impl RazerDriver {
    /// 命令を 1 回送り、成功 (状態 02) の応答 91B を返す。
    /// ビジー/無応答は数回やり直し、それでも無応答なら `Disconnected` (スリープ中)。
    fn req(&self, class: u8, id: u8, size: u8, args: &[u8]) -> HubResult<[u8; 91]> {
        let frame = build(class, id, size, args);
        let dev = self.dev.lock().unwrap_or_else(|p| p.into_inner());
        let mut last = ST_TIMEOUT;
        for attempt in 0..4 {
            if attempt > 0 {
                sleep(Duration::from_millis(100));
            }
            dev.send_feature_report(&frame)
                .map_err(|_| HubError::Disconnected)?;
            sleep(Duration::from_millis(60));
            let mut buf = [0u8; 91];
            dev.get_feature_report(&mut buf)
                .map_err(|_| HubError::Disconnected)?;
            last = buf[1];
            match last {
                ST_OK => return Ok(buf),
                ST_UNSUPPORTED => return Err(HubError::Unsupported("この命令")),
                ST_BUSY | ST_TIMEOUT => continue,
                other => {
                    return Err(HubError::Protocol(format!(
                        "命令が拒否されました (状態 {other:02X})"
                    )))
                }
            }
        }
        if last == ST_TIMEOUT {
            Err(HubError::Disconnected)
        } else {
            Err(HubError::Protocol("デバイスがビジー状態です".into()))
        }
    }

    fn read_polling(&self) -> HubResult<Option<i64>> {
        let r = self.req(0x00, 0x85, 0x01, &[])?;
        Ok(match r[9] {
            1 => Some(1000),
            2 => Some(500),
            8 => Some(125),
            _ => None,
        })
    }

    /// DPI ステージ一覧と、現在のステージ (0 始まり)。
    /// 応答: [保存先, 現在(1始まり), 個数, (番号, X, Y, 0, 0) × 個数]
    fn read_stages(&self) -> HubResult<(Vec<DpiStage>, usize)> {
        let r = self.req(0x04, 0x86, 0x26, &[1])?;
        let a = &r[9..];
        let count = (a[2] as usize).clamp(1, MAX_STAGES);
        let active = (a[1] as usize).saturating_sub(1).min(count - 1);
        let mut stages = Vec::with_capacity(count);
        for i in 0..count {
            let e = &a[3 + i * 7..3 + i * 7 + 7];
            let x = u16::from_be_bytes([e[1], e[2]]) as u32;
            let y = u16::from_be_bytes([e[3], e[4]]) as u32;
            stages.push(DpiStage {
                x,
                y: if y == 0 || y == x { None } else { Some(y) },
                color: Rgb::new(255, 255, 255),
                enabled: true,
            });
        }
        Ok((stages, active))
    }

    /// 現在の DPI を即時に変える (実機検証済みの命令)。
    fn set_dpi(&self, x: u32, y: u32) -> HubResult<()> {
        let x = x.clamp(DPI_MIN, DPI_MAX) as u16;
        let y = y.clamp(DPI_MIN, DPI_MAX) as u16;
        let a = [
            1,
            (x >> 8) as u8,
            x as u8,
            (y >> 8) as u8,
            y as u8,
            0,
            0,
        ];
        self.req(0x04, 0x05, 0x07, &a).map(|_| ())
    }

    fn write_stages(&self, stages: &[DpiStage], active: usize) -> HubResult<()> {
        if stages.is_empty() {
            return Err(HubError::Invalid("DPI ステージが空です".into()));
        }
        let n = stages.len().min(MAX_STAGES);
        let active = active.min(n - 1);
        let mut a = vec![1u8, (active + 1) as u8, n as u8];
        for (i, s) in stages[..n].iter().enumerate() {
            let x = s.x.clamp(DPI_MIN, DPI_MAX) as u16;
            let y = s.y.unwrap_or(s.x).clamp(DPI_MIN, DPI_MAX) as u16;
            a.extend_from_slice(&[
                (i + 1) as u8,
                (x >> 8) as u8,
                x as u8,
                (y >> 8) as u8,
                y as u8,
                0,
                0,
            ]);
        }
        // ステージ一覧の書き込み (04/06) は未検証。ステージが 1 個だけなら、
        // 失敗しても検証済みの即時 DPI 変更 (04/05) で目的は果たせる。
        if let Err(e) = self.req(0x04, 0x06, 0x26, &a) {
            if n != 1 {
                return Err(e);
            }
        }
        let cur = &stages[active];
        self.set_dpi(cur.x, cur.y.unwrap_or(cur.x))
    }

    fn read_button(&self, i: usize) -> HubResult<ButtonAction> {
        let id = button_id(i).ok_or_else(|| HubError::Invalid("ボタン番号".into()))?;
        let args = [1, id, 0, 0, 0, 0, 0, 0, 0, 0];
        let r = self.req(0x02, 0x8C, 0x0A, &args)?;
        Ok(decode(&r[9..19]))
    }

    fn write_button(&self, i: usize, action: &ButtonAction) -> HubResult<()> {
        let id = button_id(i).ok_or_else(|| HubError::Invalid("ボタン番号".into()))?;
        let rec = encode(id, action)?;
        self.req(0x02, 0x0C, 0x0A, &rec).map(|_| ())
    }
}

// ==================================================================== caps

fn build_caps() -> Capabilities {
    use section::*;
    Capabilities {
        settings: vec![SettingSpec::choice(
            "polling",
            PERFORMANCE,
            "ポーリングレート",
            vec![
                ChoiceOpt::new(125, "125 Hz"),
                ChoiceOpt::new(500, "500 Hz"),
                ChoiceOpt::new(1000, "1000 Hz"),
            ],
        )
        .help("マウスの報告頻度。電源を入れ直しても保持されます")],
        actions: vec![],
        profiles: None,
        mouse: Some(MouseCaps {
            dpi_min: DPI_MIN,
            dpi_max: DPI_MAX,
            dpi_step: 50,
            min_stages: 1,
            max_stages: MAX_STAGES,
            xy_split: false,
            stage_colors: false,
            stage_toggle: false,
            buttons: TOP_BUTTONS
                .iter()
                .map(|(_, n)| ButtonSlot {
                    name: (*n).to_string(),
                })
                .chain((1..=SIDE_COUNT).map(|n| ButtonSlot {
                    name: format!("サイドボタン {n}"),
                }))
                .collect(),
            button_kinds: vec![
                ButtonActionKind::Key,
                ButtonActionKind::Mouse,
                ButtonActionKind::Disabled,
            ],
            require_left_click: true,
            macros: None,
            live_buttons: vec![],
            adaptive_dpi: None,
        }),
        keyboard: None,
        lighting: vec![],
        battery: true,
        peq: None,
        firmware_feed: None,
    }
}

// ==================================================================== DeviceDriver

impl DeviceDriver for RazerDriver {
    fn info(&self) -> DeviceInfo {
        let mut i = self.info.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match self.req(0x00, 0x81, 0x02, &[]) {
            Ok(r) => {
                i.firmware = Some(format!("{}.{}", r[9], r[10]));
                i.asleep = false;
            }
            Err(HubError::Disconnected) => {
                i.asleep = true;
            }
            Err(_) => {}
        }
        if let Ok(b) = self.battery() {
            i.battery = Some(b);
            i.asleep = false;
        }
        i.supported = true;
        i
    }

    fn caps(&self) -> Capabilities {
        self.caps.clone()
    }

    fn read(&self) -> HubResult<DeviceState> {
        let mut settings = std::collections::BTreeMap::new();
        if let Some(hz) = self.read_polling()? {
            settings.insert("polling".to_string(), SettingValue::Choice(hz));
        }
        let (stages, active) = self.read_stages()?;
        let mut buttons = Vec::with_capacity(SLOT_COUNT);
        for i in 0..SLOT_COUNT {
            buttons.push(self.read_button(i)?);
        }
        Ok(DeviceState {
            profile: ProfileState::default(),
            settings,
            mouse: Some(MouseState {
                stages,
                active_stage: active,
                buttons,
                macros: vec![],
                adaptive: None,
            }),
            keyboard: None,
            lighting: std::collections::BTreeMap::new(),
            peq: None,
        })
    }

    fn apply(&self, change: &Change) -> HubResult<()> {
        match change {
            Change::Setting { id, value } => match id.as_str() {
                "polling" => {
                    let code = match value.as_choice() {
                        1000 => 1u8,
                        500 => 2,
                        125 => 8,
                        _ => return Err(HubError::Invalid("ポーリングレート".into())),
                    };
                    self.req(0x00, 0x05, 0x01, &[code]).map(|_| ())
                }
                _ => Err(HubError::Unsupported("setting")),
            },
            Change::DpiStages { stages, active } => self.write_stages(stages, *active),
            Change::ActiveStage(a) => {
                let (stages, _) = self.read_stages()?;
                self.write_stages(&stages, *a)
            }
            Change::Button { slot, action } => {
                if *slot >= SLOT_COUNT {
                    return Err(HubError::Invalid("ボタン番号".into()));
                }
                self.write_button(*slot, action)
            }
            _ => Err(HubError::Unsupported("change")),
        }
    }

    fn battery(&self) -> HubResult<Battery> {
        // 07/80: 引数 [0, 0..255]。充電状態の命令 (07/84) はこの機種では非対応。
        let r = self.req(0x07, 0x80, 0x02, &[])?;
        let percent = ((r[10] as u32 * 100 + 127) / 255).min(100) as u8;
        Ok(Battery {
            percent: Some(percent),
            charging: false,
        })
    }
}

// ==================================================================== テスト

#[cfg(test)]
mod tests {
    use super::*;

    // 実機から読んだ記録 (サイド12 = F3, サイド7 = 中クリック)。
    const SIDE12: [u8; 10] = [0x01, 0x4B, 0x00, 0x02, 0x02, 0x00, 0x3C, 0, 0, 0];
    const SIDE7: [u8; 10] = [0x01, 0x46, 0x00, 0x01, 0x01, 0x03, 0, 0, 0, 0];

    #[test]
    fn decode_real_records() {
        assert_eq!(
            decode(&SIDE12),
            ButtonAction::Key(KeyStroke {
                mods: 0,
                usage: 0x3C
            })
        );
        assert_eq!(decode(&SIDE7), ButtonAction::Mouse(MouseFn::Middle));
    }

    #[test]
    fn encode_roundtrip() {
        let a = ButtonAction::Key(KeyStroke {
            mods: 0,
            usage: 0x1D,
        });
        let rec = encode(0x4B, &a).unwrap();
        assert_eq!(rec, [1, 0x4B, 0, 2, 2, 0, 0x1D, 0, 0, 0]);
        assert_eq!(decode(&rec), a);
        let m = ButtonAction::Mouse(MouseFn::Middle);
        assert_eq!(decode(&encode(0x46, &m).unwrap()), m);
    }

    #[test]
    fn frame_layout() {
        let f = build(0x00, 0x81, 0x02, &[]);
        assert_eq!(f[0], 0);
        assert_eq!(f[2], TID);
        assert_eq!(f[6], 0x02);
        assert_eq!(f[7], 0x00);
        assert_eq!(f[8], 0x81);
        let x = f[3..89].iter().fold(0u8, |a, b| a ^ b);
        assert_eq!(f[89], x);
    }
}
