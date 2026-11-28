//! AKKO 2.4 GHz wireless keyboards on Evision receiver 320F:506B (tested on AKKO 3098N).
//!
//! Vendor collection FF1C:0092 on interface 1, 64-byte input / output report 04.
//! Uses the same START / BATTERY / END transaction as `aula_mouse`:
//!
//!   host  04 00 00 01 00 ...        START     reply  04 00 00 01 00 00 00 01 ...
//!   host  04 00 00 1A 00 ...        battery   reply  04 00 00 1A 00 00 00 01 LL ST
//!   host  04 00 00 02 00 ...        END       reply  04 00 00 02 00 00 00 01 ...
//!         LL = level 1..=100 (measured 0x0B = 11%, 0x0F = 15%, 0x18 = 24% while charging),
//!         ST = 0x01 on both discharging and cable-charging over 2.4 GHz (charging flag not reported).
//!
//! When the keyboard enters light RF sleep (after ~10 s without keystrokes), the receiver replies
//! `04 AA 00 AA 00 ...` (wireless timeout). Once a reading has been seen, silence / timeout leaves
//! the device out of the poll output so the app keeps the last known level as asleep until the next
//! keystroke wakes the RF link.
use std::sync::atomic::{AtomicBool, Ordering};

use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{self, HidColl, HidDev};
use crate::util::Deadline;

const VID: u16 = 0x320F;
const PID: u16 = 0x506B;
const REPORT: u8 = 0x04;
const START: u8 = 0x01;
const END: u8 = 0x02;
const BATTERY: u8 = 0x1A;

static ANSWERED_ONCE: AtomicBool = AtomicBool::new(false);

pub fn request(cmd: u8) -> [u8; 64] {
    let mut r = [0u8; 64];
    r[0] = REPORT;
    r[3] = cmd;
    r
}

#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// Reply to a transaction command (START / END).
    Reply(u8),
    /// Battery reply: (level 1..=100, charging). None when out of range.
    Battery(Option<(i32, bool)>),
    /// Receiver wireless timeout (`04 AA 00 AA ...`): keyboard asleep or off.
    Asleep,
}

/// Decodes one input report (report ID included).
pub fn decode(r: &[u8]) -> Option<Frame> {
    if r.len() >= 4 && r[0] == REPORT && r[1] == 0xAA && r[2] == 0 && r[3] == 0xAA {
        return Some(Frame::Asleep);
    }
    if r.len() < 8 || r[0] != REPORT || r[1] != 0 || r[2] != 0 || r[4..7] != [0, 0, 0] {
        return None;
    }
    if r[3] != BATTERY {
        return Some(Frame::Reply(r[3]));
    }
    if r.len() < 10 {
        return None;
    }
    let (level, state) = (r[8], r[9]);
    Some(Frame::Battery((1..=100).contains(&level).then_some((level as i32, state == 2))))
}

enum Reading {
    Battery(i32, bool),
    Asleep,
}

fn wait_reply(d: &HidDev, cmd: u8, end: &Deadline) -> Option<Frame> {
    while !end.passed() {
        match d.read(end.left_ms().min(100)).and_then(|r| decode(&r)) {
            Some(Frame::Asleep) => return Some(Frame::Asleep),
            Some(Frame::Reply(c)) if c == cmd => return Some(Frame::Reply(c)),
            Some(Frame::Battery(b)) if cmd == BATTERY => return Some(Frame::Battery(b)),
            _ => {}
        }
    }
    None
}

fn read(c: &HidColl) -> Option<Reading> {
    let d = HidDev::open(c)?;
    d.flush();
    if !d.write_timeout(&request(START), 150) {
        return None;
    }
    let started = matches!(wait_reply(&d, START, &Deadline::in_ms(450)), Some(Frame::Reply(START)));
    if !started {
        return Some(Reading::Asleep);
    }
    let mut battery = None;
    if d.write_timeout(&request(BATTERY), 150) {
        if let Some(Frame::Battery(b)) = wait_reply(&d, BATTERY, &Deadline::in_ms(500)) {
            battery = b;
        }
    }
    // Always close an opened transaction.
    if d.write_timeout(&request(END), 100) {
        let _ = wait_reply(&d, END, &Deadline::in_ms(200));
    }
    match battery {
        Some((level, charging)) => Some(Reading::Battery(level, charging)),
        None => Some(Reading::Asleep),
    }
}

fn device_name(c: &HidColl) -> String {
    let p = hid::product_string(c);
    let p = p.trim();
    if p.is_empty() { "AKKO wireless keyboard".into() } else { p.to_string() }
}

pub fn poll(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    let colls = ctx.find(VID, PID, |c| c.iface == 1 && c.page() == 0xFF1C && c.usage() == 0x0092 && c.in_len() == 64 && c.out_len() == 64);
    let Some(c) = colls.first() else { return };
    let base = DeviceStatus {
        key: "akko:320f:506b".into(),
        name: device_name(c),
        kind: DeviceKind::Keyboard,
        via: "2.4 GHz receiver".into(),
        hw: Some((VID, PID)),
        grace_sec: 1800,
        ..Default::default()
    };
    match read(c) {
        Some(Reading::Battery(level, charging)) => {
            ANSWERED_ONCE.store(true, Ordering::Relaxed);
            ctx.add(DeviceStatus { percent: level, charging, ..base }, VID, PID);
        }
        _ if ANSWERED_ONCE.load(Ordering::Relaxed) => {
            // Asleep: leave it out so the app keeps the last known level.
            ctx.claim(VID, PID);
        }
        _ => {
            ctx.add(DeviceStatus { connected: false, ..base }, VID, PID);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(bytes: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 64];
        f[..bytes.len()].copy_from_slice(bytes);
        f
    }

    #[test]
    fn requests() {
        assert_eq!(request(START)[..5], [0x04, 0x00, 0x00, 0x01, 0x00]);
        assert_eq!(request(BATTERY)[..5], [0x04, 0x00, 0x00, 0x1A, 0x00]);
        assert_eq!(request(END)[..5], [0x04, 0x00, 0x00, 0x02, 0x00]);
    }

    #[test]
    fn battery_replies() {
        // Measured on AKKO 3098N (320F:506B): 11% and 15% on battery (r[7]=0x01, r[9]=0x01).
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x1A, 0, 0, 0, 0x01, 0x0B, 0x01])), Some(Frame::Battery(Some((11, false)))));
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x1A, 0, 0, 0, 0x01, 0x0F, 0x01])), Some(Frame::Battery(Some((15, false)))));
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x1A, 0, 0, 0, 0x01, 0x50, 0x02])), Some(Frame::Battery(Some((80, true)))));
    }

    #[test]
    fn handshake_and_asleep() {
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x01, 0, 0, 0, 0x01])), Some(Frame::Reply(START)));
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x02, 0, 0, 0, 0x01])), Some(Frame::Reply(END)));
        assert_eq!(decode(&frame(&[0x04, 0xAA, 0, 0xAA, 0, 0, 0, 0, 0])), Some(Frame::Asleep));
    }

    #[test]
    fn invalid_frames() {
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x1A, 0, 0, 0, 0x01, 0x00, 0x01])), Some(Frame::Battery(None)));
        assert_eq!(decode(&frame(&[0x04, 0, 0, 0x1A, 0, 0, 0, 0x01, 0x65, 0x01])), Some(Frame::Battery(None)));
        assert_eq!(decode(&frame(&[0x05, 0, 0, 0x1A, 0, 0, 0, 0x01, 0x50, 0x01])), None);
        assert_eq!(decode(&[0x04, 0, 0]), None);
    }
}
