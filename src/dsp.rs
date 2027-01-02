//! Standard AM8 only (3142:A010, MI_04, FF00:55AA).
//! ACP controls are volatile. Never use these selectors for bootloader operations.
//! Interoperability evidence: NightXXT/am8lab and Austrum-lab/fifine-am8.
use crate::protocol::{EqChannel, EqPoint};
use crate::transport::Transport as HidDevice;
use sha2::{Digest, Sha256};
use std::{thread, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    gain: u8,
    gate: u8,
    eq: u8,
    phones: u8,
    dac: u8,
}

impl Layout {
    const fn nodes(self) -> [u8; 5] {
        [self.gain, self.gate, self.eq, self.phones, self.dac]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    Gain,
    Gate,
    Eq,
    Phones,
    Dac,
}

const KINDS: [NodeKind; 5] = [
    NodeKind::Gain,
    NodeKind::Gate,
    NodeKind::Eq,
    NodeKind::Phones,
    NodeKind::Dac,
];

const LAYOUT_073: Layout = Layout {
    gain: 0x95,
    gate: 0x90,
    eq: 0x99,
    phones: 0x8d,
    dac: 9,
};

const LAYOUT_074: Layout = Layout {
    gain: 0x97,
    gate: 0x92,
    eq: 0x9b,
    phones: 0x8d,
    dac: 9,
};

const GRAPH_073: &str = "bd9dbe74994cbb96cb2981c6bb340aae5b894409cf290378c6e0201ffc2f131d";
const GRAPH_074: &str = "3108e6f8b00964cf1c95cfd0f6cc2ece95f88ef6ff9ba99cabf5f250f7deea2c";
type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone)]
pub enum Action {
    Inspect,
    Apply {
        gain: i16,
        mute: bool,
        gate: bool,
        threshold: i16,
        mono: bool,
        preamp: i16,
    },
    Equalizer(EqChannel, Vec<EqPoint>),
    Restore,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub summary: String,
    pub writable: bool,
    pub gain: i16,
    pub muted: bool,
    pub gate: bool,
    pub threshold: i16,
    pub mono: bool,
    pub preamp: i16,
    pub mic: Vec<EqPoint>,
    pub phones: Vec<EqPoint>,
    pub changed: bool,
}

fn packet(op: u8, payload: &[u8]) -> [u8; 257] {
    let mut report = [0; 257];
    report[1..5].copy_from_slice(&[0xa5, 0x5a, op, payload.len() as u8]);
    report[5..5 + payload.len()].copy_from_slice(payload);
    report[5 + payload.len()] = 0x16;
    report
}

fn reply(data: &[u8], op: u8) -> Option<&[u8]> {
    let b = data.strip_prefix(&[0]).unwrap_or(data);
    if !b.starts_with(&[0xa5, 0x5a, op]) {
        return None;
    }
    let n = usize::from(*b.get(3)?);
    if n == 0 || b.get(4 + n) != Some(&0x16) {
        return None;
    }
    Some(&b[4..4 + n])
}

trait Port {
    fn query(&self, op: u8, payload: &[u8], seq: Option<u8>) -> Result<Vec<u8>>;
    fn set(&self, op: u8, index: usize, value: i16) -> Result<()>;
}

impl Port for HidDevice {
    fn query(&self, op: u8, payload: &[u8], seq: Option<u8>) -> Result<Vec<u8>> {
        let pkt = packet(op, payload);
        for _ in 0..3 {
            self.send_output_report(&pkt)
                .map_err(|_| format!("SET_REPORT failed at 0x{op:02X}"))?;
            for _ in 0..6 {
                thread::sleep(Duration::from_millis(25));
                let mut raw = [0; 257];
                let n = self
                    .get_input_report(&mut raw)
                    .map_err(|_| format!("GET_REPORT failed at 0x{op:02X}"))?;
                if let Some(b) = reply(&raw[..n], op) {
                    if op == 0x80
                        && (b.first() != Some(&seq.unwrap_or(0))
                            || (seq.unwrap_or(0) == 0 && b.get(3) != payload.first()))
                    {
                        continue;
                    }
                    return Ok(b.to_vec());
                }
            }
        }
        Err(format!("Missing or stale ACP reply at 0x{op:02X}"))
    }
    fn set(&self, op: u8, index: usize, value: i16) -> Result<()> {
        let allowed = match op {
            0x95 | 0x97 => matches!(index, 1 | 2),
            0x90 | 0x92 => index <= 1,
            0x99 | 0x9b | 0x8d => index < 53 && index != 2,
            9 => index == 7 && matches!(value, 0 | 2),
            _ => false,
        };
        if !allowed {
            return Err("Unexpected DSP selector".into());
        }
        let [lo, hi] = value.to_le_bytes();
        self.send_output_report(&packet(op, &[index as u8, lo, hi]))
            .map_err(|_| format!("Write failed at 0x{op:02X}/{index}"))?;
        thread::sleep(Duration::from_millis(120));
        Ok(())
    }
}

fn identity(io: &impl Port) -> Result<Vec<u8>> {
    let id = io.query(0, &[], None)?;
    if !matches!(id.as_slice(), [0x42, _, _, _, _, _, _, _, _, _, 2, 0x42, 0x35, 1]) {
        return Err("Unrecognized AM8 B5 identity. Controls locked.".into());
    }
    Ok(id)
}

fn graph(io: &impl Port) -> Result<(usize, Option<Layout>)> {
    let mode = io.query(0x80, &[6], None)?;
    if !matches!(mode.as_slice(), [0, 255, 0, 6, _, 0, 1]) || io.query(0xfc, &[], None)? != b"HunXiang" {
        return Err("Unknown DSP mode or device tag".into());
    }
    let mut data = Vec::new();
    let mut size = 0;
    for seq in 0..32 {
        let p = io.query(0x80, &[2], Some(seq))?;
        let start = if seq == 0 {
            if p.len() < 7 || p[1..4] != [255, 0, 2] {
                return Err("Bad DSP header".into());
            }
            size = usize::from(u16::from_le_bytes([p[4], p[5]]));
            6
        } else {
            1
        };
        if p.len() < start + 2 || p[0] != seq {
            return Err("Bad DSP sequence".into());
        }
        data.extend_from_slice(&p[start..p.len() - 1]);
        if data.len() > size {
            return Err("DSP table too long".into());
        }
        match p.last() {
            Some(0) => {}
            Some(1) if size == data.len() => {
                let digest = format!("{:x}", Sha256::digest(&data));
                let layout = if size == 2931 && digest == GRAPH_073 {
                    Some(LAYOUT_073)
                } else if size == 2997 && digest == GRAPH_074 {
                    Some(LAYOUT_074)
                } else {
                    None
                };
                return Ok((size, layout));
            }
            _ => return Err("Incomplete DSP table".into()),
        }
    }
    Err("DSP table exceeded 32 packets".into())
}

fn block(io: &impl Port, op: u8, kind: NodeKind) -> Result<Vec<i16>> {
    let p = io.query(op, &[], None)?;
    let len = match kind {
        NodeKind::Gain => 3,
        NodeKind::Gate => 5,
        NodeKind::Eq | NodeKind::Phones => 53,
        NodeKind::Dac => 14,
    };
    if p.len() != 1 + len * 2 || p[0] != 255 {
        return Err(format!("0x{op:02X}: expected {len} words, got {} bytes", p.len()));
    }
    let w: Vec<_> = p[1..]
        .chunks_exact(2)
        .map(|p| i16::from_le_bytes([p[0], p[1]]))
        .collect();
    let ok = match kind {
        NodeKind::Gain => matches!(w[0], 0 | 1) && matches!(w[1], 0 | 1) && (-9000..=2400).contains(&w[2]),
        NodeKind::Gate => matches!(w[0], 0 | 1) && (-10000..=0).contains(&w[1]),
        NodeKind::Dac => w[0] == 3 && (0..=8).contains(&w[1]) && (0..=3).contains(&w[2]) && matches!(w[7], 0 | 2),
        NodeKind::Eq | NodeKind::Phones => {
            matches!(w[0], 0 | 1)
                && (-6144..=4608).contains(&w[1])
                && w[3..].chunks_exact(5).all(|b| {
                    b[0] == 0
                        || (b[0] == 1
                            && (0..=6).contains(&b[1])
                            && (20..=20100).contains(&b[2])
                            && b[3] > 0
                            && (-6144..=6144).contains(&b[4]))
                })
        }
    };
    if !ok {
        return Err(format!("Unexpected values in 0x{op:02X}"));
    }
    Ok(w)
}

fn points(words: &[i16]) -> Vec<EqPoint> {
    if words[0] == 0 {
        return vec![];
    }
    words[3..]
        .chunks_exact(5)
        .filter(|b| b[0] == 1)
        .map(|b| EqPoint {
            filter_type: b[1] as u16,
            frequency_hz: b[2] as u16,
            q: b[3] as f32 / 1024.,
            gain_db: b[4] as f32 / 256.,
        })
        .collect()
}

fn encode_eq(words: &mut [i16], channel: EqChannel, pts: &[EqPoint]) -> Result<()> {
    crate::protocol::eq_report(channel, pts).map_err(str::to_owned)?;
    words[0] = i16::from(!pts.is_empty());
    for (i, b) in words[3..].chunks_exact_mut(5).enumerate() {
        if let Some(p) = pts.get(i) {
            b.copy_from_slice(&[
                1,
                p.filter_type as i16,
                p.frequency_hz as i16,
                (p.q * 1024.).round() as i16,
                (p.gain_db * 256.).round() as i16,
            ]);
        } else {
            b[0] = 0;
        }
    }
    Ok(())
}

type Blocks = [Vec<i16>; 5];
fn blocks(io: &impl Port, layout: Layout) -> Result<Blocks> {
    Ok([
        block(io, layout.gain, NodeKind::Gain)?,
        block(io, layout.gate, NodeKind::Gate)?,
        block(io, layout.eq, NodeKind::Eq)?,
        block(io, layout.phones, NodeKind::Phones)?,
        block(io, layout.dac, NodeKind::Dac)?,
    ])
}

fn replace(io: &impl Port, layout: Layout, op: u8, kind: NodeKind, was: &[i16], next: &[i16]) -> Result<()> {
    if kind == NodeKind::Dac {
        if was[7] != next[7] {
            io.set(op, 7, next[7])?;
        }
        if block(io, op, kind)?[7] != next[7] {
            return Err("Headphone mode did not latch".into());
        }
        return Ok(());
    }
    let bypass = layout == LAYOUT_073
        && matches!(kind, NodeKind::Eq | NodeKind::Phones | NodeKind::Gate)
        && was[0] == 1
        && was[1..] != next[1..];
    let enable_first = layout == LAYOUT_074
        && matches!(kind, NodeKind::Eq | NodeKind::Phones)
        && was[0] == 0
        && next[0] == 1;
    let mut after_enable = None;
    if bypass {
        io.set(op, 0, 0)?;
    } else if enable_first {
        // On 0.7.4 / 0.7.6, toggling EQ enable 0 -> 1 resets band parameters to defaults,
        // so enable first and write every field that differs from the reset state.
        io.set(op, 0, 1)?;
        after_enable = Some(block(io, op, kind)?);
    }
    let base = after_enable.as_deref().unwrap_or(was);
    for i in 1..next.len() {
        if base[i] != next[i] {
            io.set(op, i, next[i])?;
        }
    }
    let enabled_now = if bypass {
        0
    } else if enable_first {
        1
    } else {
        was[0]
    };
    if enabled_now != next[0] {
        io.set(op, 0, next[0])?;
    }
    if block(io, op, kind)? != next {
        return Err(format!("Readback mismatch at 0x{op:02X}"));
    }
    Ok(())
}

enum Inspection {
    ReadOnly(String),
    Editable(Box<Session>),
}

struct Session {
    id: Vec<u8>,
    layout: Layout,
    initial: Blocks,
    last: Blocks,
    summary: String,
    writable: bool,
}

impl Session {
    fn inspect(io: &impl Port) -> Result<Inspection> {
        let id = identity(io)?;
        let (size, matched) = graph(io)?;
        let layout = match (&id[1..4], matched) {
            ([0, 7, 1 | 3], Some(l)) if l == LAYOUT_073 => Some(l),
            ([0, 7, 4 | 6], Some(l)) if l == LAYOUT_074 => Some(l),
            _ => None,
        };
        let writable = layout.is_some();
        let summary = format!(
            "B5 {}.{}.{} · DSP {size} bytes · {}",
            id[1],
            id[2],
            id[3],
            if writable {
                "matched · experimental"
            } else {
                "read only"
            }
        );
        // Never query individual selectors unless the graph hash and version match a verified layout.
        let Some(layout) = layout else {
            return Ok(Inspection::ReadOnly(summary));
        };
        let initial = blocks(io, layout).map_err(|why| format!("{summary} · {why}"))?;
        Ok(Inspection::Editable(Box::new(Self {
            id,
            layout,
            last: initial.clone(),
            initial,
            summary,
            writable,
        })))
    }

    fn view(&self) -> View {
        let [gain, gate, eq, hp, dac] = &self.last;
        View {
            summary: self.summary.clone(),
            writable: self.writable,
            gain: gain[2],
            muted: gain[1] == 1,
            gate: gate[0] == 1,
            threshold: gate[1],
            mono: dac[7] == 2,
            preamp: hp[1],
            mic: points(eq),
            phones: points(hp),
            changed: self.last[..4] != self.initial[..4] || dac[7] != self.initial[4][7],
        }
    }

    fn execute(&mut self, io: &impl Port, action: Action) -> Result<View> {
        if !self.writable || identity(io)? != self.id {
            return Err("Device changed or read only. Inspect again.".into());
        }
        let before = blocks(io, self.layout)?;
        let restore = matches!(action, Action::Restore);
        if !restore && (before[..4] != self.last[..4] || before[4][7] != self.last[4][7]) {
            return Err("Settings changed outside Lite. Read DSP again before editing.".into());
        }
        let mut next = before.clone();
        match action {
            Action::Apply {
                gain,
                mute,
                gate,
                threshold,
                mono,
                preamp,
            } => {
                if !(-1200..=1200).contains(&gain)
                    || !(-8000..=-1500).contains(&threshold)
                    || !(-3072..=1536).contains(&preamp)
                {
                    return Err("Value outside control range".into());
                }
                next[0][1] = i16::from(mute);
                next[0][2] = gain;
                next[1][0] = i16::from(gate);
                next[1][1] = threshold;
                next[4][7] = if mono { 2 } else { 0 };
                if next[3][1] != preamp {
                    if next[3][0] == 0 && next[3][3..].chunks_exact(5).any(|p| p[0] != 0) {
                        return Err("Apply your headphone EQ first to avoid enabling stored filters.".into());
                    }
                    next[3][0] = 1;
                    next[3][1] = preamp;
                }
            }
            Action::Equalizer(ch, pts) => {
                let i = if ch == EqChannel::Microphone { 2 } else { 3 };
                encode_eq(&mut next[i], ch, &pts)?;
            }
            Action::Restore => next = self.initial.clone(),
            Action::Inspect => return Err("Use inspection before editing".into()),
        }
        let nodes = self.layout.nodes();
        let mut touched = Vec::new();
        for (i, &node) in nodes.iter().enumerate() {
            let kind = KINDS[i];
            if before[i] == next[i] || (kind == NodeKind::Dac && before[i][7] == next[i][7]) {
                continue;
            }
            touched.push(i);
            if let Err(why) = replace(io, self.layout, node, kind, &before[i], &next[i]) {
                let mut recovered = identity(io).ok().as_ref() == Some(&self.id);
                if recovered {
                    for &j in touched.iter().rev() {
                        let op = nodes[j];
                        let k = KINDS[j];
                        let result = block(io, op, k).and_then(|now| replace(io, self.layout, op, k, &now, &before[j]));
                        if result.is_err() {
                            recovered = false;
                        }
                    }
                }
                if !recovered {
                    self.writable = false;
                }
                return Err(format!(
                    "{why}. {}",
                    if recovered {
                        "Previous values restored."
                    } else {
                        "Restore unconfirmed. Stop and reconnect."
                    }
                ));
            }
        }
        self.last = next;
        Ok(self.view())
    }
}

/// Lives on the same worker as the USB handle. Never share a baseline between connections.
#[derive(Default)]
pub struct Controller(Option<Session>);
impl Controller {
    pub(crate) fn run(&mut self, io: &HidDevice, action: Action) -> Result<View> {
        if matches!(action, Action::Inspect) {
            // An unsupported table is a valid, read-only inspection result.
            let mut s = match Session::inspect(io) {
                Ok(Inspection::Editable(s)) => *s,
                Ok(Inspection::ReadOnly(summary)) => {
                    self.0 = None;
                    return Ok(View {
                        summary,
                        ..Default::default()
                    });
                }
                Err(why) => {
                    self.0 = None;
                    return Err(why);
                }
            };
            if let Some(old) = &self.0
                && old.id == s.id
                && old.writable
                && s.writable
            {
                s.initial = old.initial.clone();
            }
            let v = s.view();
            self.0 = Some(s);
            Ok(v)
        } else {
            self.0.as_mut().ok_or("Read DSP before editing")?.execute(io, action)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    const ID: [u8; 14] = [66, 0, 7, 1, 2, 43, 2, 2, 23, 2, 2, 66, 53, 1];
    #[test]
    fn foreign_graph_and_new_rgb_firmware_never_touch_dsp_nodes() {
        struct Unknown(u8);
        impl Port for Unknown {
            fn query(&self, op: u8, payload: &[u8], _: Option<u8>) -> Result<Vec<u8>> {
                let mut id = ID;
                id[3] = self.0;
                match (op, payload) {
                    (0, []) => Ok(id.to_vec()),
                    (0xfc, []) => Ok(b"HunXiang".to_vec()),
                    (0x80, [6]) => Ok(vec![0, 255, 0, 6, 0, 0, 1]),
                    (0x80, [2]) => Ok(vec![0, 255, 0, 2, 1, 0, 1, 1]),
                    _ => panic!("inspecting unknown DSP must stop after the layout"),
                }
            }
            fn set(&self, _: u8, _: usize, _: i16) -> Result<()> {
                panic!("unexpected write")
            }
        }
        for minor in [1, 3, 4, 5, 6] {
            assert!(matches!(Session::inspect(&Unknown(minor)), Ok(Inspection::ReadOnly(_))));
        }
    }

    struct Fake {
        id: [u8; 14],
        layout: Layout,
        values: RefCell<Blocks>,
        writes: Cell<usize>,
        drop_at: usize,
    }
    impl Port for Fake {
        fn query(&self, op: u8, _: &[u8], _: Option<u8>) -> Result<Vec<u8>> {
            if op == 0 {
                return Ok(self.id.to_vec());
            }
            let i = self.layout.nodes().iter().position(|&n| n == op).ok_or("node")?;
            Ok([255]
                .into_iter()
                .chain(self.values.borrow()[i].iter().flat_map(|w| w.to_le_bytes()))
                .collect())
        }
        fn set(&self, op: u8, index: usize, value: i16) -> Result<()> {
            let i = self.layout.nodes().iter().position(|&n| n == op).unwrap();
            self.writes.set(self.writes.get() + 1);
            if self.writes.get() != self.drop_at {
                self.values.borrow_mut()[i][index] = value;
            }
            Ok(())
        }
    }
    fn fixture_for(id: [u8; 14], layout: Layout, drop_at: usize) -> (Fake, Session) {
        let mut initial = [
            vec![1, 0, 600],
            vec![0, -4500, 3, 5, 500],
            vec![0; 53],
            vec![0; 53],
            vec![0; 14],
        ];
        initial[4][0] = 3;
        (
            Fake {
                id,
                layout,
                values: RefCell::new(initial.clone()),
                writes: Cell::new(0),
                drop_at,
            },
            Session {
                id: id.to_vec(),
                layout,
                last: initial.clone(),
                initial,
                summary: String::new(),
                writable: true,
            },
        )
    }
    fn fixture(drop_at: usize) -> (Fake, Session) {
        fixture_for(ID, LAYOUT_073, drop_at)
    }
    fn change() -> Action {
        Action::Apply {
            gain: 300,
            mute: true,
            gate: true,
            threshold: -4800,
            mono: true,
            preamp: -256,
        }
    }
    #[test]
    fn exact_framing_and_stale_reply_rejection() {
        let bytes = packet(0, &ID);
        assert_eq!(reply(&bytes, 0), Some(ID.as_slice()));
        assert_eq!(reply(&bytes[1..], 0), Some(ID.as_slice()));
        assert_eq!(reply(&bytes, LAYOUT_073.gate), None);
        assert_eq!(reply(&bytes[..18], 0), None);
    }
    #[test]
    fn layout_074_apply_and_restore_uses_shifted_nodes() {
        for minor in [4, 6] {
            let mut id = ID;
            id[3] = minor;
            let (io, mut s) = fixture_for(id, LAYOUT_074, 0);
            let v = s.execute(&io, change()).unwrap();
            assert!(v.muted && v.gate && v.mono && v.changed);
            let pt = EqPoint {
                frequency_hz: 120,
                filter_type: 4,
                q: 1.0,
                gain_db: 0.0,
            };
            let v2 = s
                .execute(&io, Action::Equalizer(EqChannel::Microphone, vec![pt.clone()]))
                .unwrap();
            assert_eq!(v2.mic, vec![pt]);
            assert!(!s.execute(&io, Action::Restore).unwrap().changed);
            assert_eq!(*io.values.borrow(), s.initial);
        }
    }
    #[test]
    fn restore_only_writes_validated_fields() {
        let (io, mut s) = fixture(0);
        let v = s.execute(&io, change()).unwrap();
        assert!(v.muted && v.gate && v.mono && v.changed);
        assert!(!s.execute(&io, Action::Restore).unwrap().changed);
        assert_eq!(*io.values.borrow(), s.initial);
    }
    #[test]
    fn dropped_parameter_rolls_back() {
        let (io, mut s) = fixture(3);
        assert!(s.execute(&io, change()).is_err());
        assert_eq!(*io.values.borrow(), s.initial);
    }
    #[test]
    fn no_write_on_mismatch_or_external_change() {
        let (io, mut s) = fixture(0);
        s.writable = false;
        assert!(s.execute(&io, change()).is_err());
        s.writable = true;
        io.values.borrow_mut()[0][2] = 700;
        assert!(s.execute(&io, change()).is_err());
        assert_eq!(io.writes.get(), 0);
    }
    #[test]
    fn independent_eq_roundtrip() {
        let (io, mut s) = fixture(0);
        let pt = EqPoint {
            frequency_hz: 1000,
            filter_type: 0,
            q: 1.,
            gain_db: -3.5,
        };
        let v = s
            .execute(&io, Action::Equalizer(EqChannel::Output, vec![pt.clone()]))
            .unwrap();
        assert_eq!(v.phones, vec![pt]);
        assert!(v.mic.is_empty());
        assert!(!s.execute(&io, Action::Restore).unwrap().changed);
    }
}
