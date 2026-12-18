#![cfg_attr(windows, windows_subsystem = "windows")]

//! termie reference plugin: a small animated tamagotchi pet.
//!
//! demonstrates the plugin protocol end to end with zero dependencies:
//! - declares a widget, then animates it on a timer: the pet idles, blinks,
//!   hops, and naps, and its stats (food, joy) drift over time
//! - reacts to host events: a `bell` startles it into a sparkly bounce,
//!   `focus_changed` cheers it up, and a `widget_clicked` pets/feeds it (click
//!   the card to interact)
//! - draws a pixel creature plus segmented gauges from rect/text primitives on a
//!   Tier-2 host (api_version >= 2, learned from the `hello` handshake); on an
//!   older host it falls back to the Tier-1 text view
//! - only sends a frame when the drawing actually changes, so an idle pet lets
//!   the terminal idle too
//! - exits cleanly when stdin closes or a `shutdown` event arrives
//!
//! protocol: newline-delimited json. host events arrive on stdin; commands go
//! out on stdout. see plugins/README.md for the full contract.

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// animation clock and pacing, in ticks
const TICK_MS: u64 = 130;
const DECAY_EVERY: u64 = 16; // stat drift cadence (~2s)
const NAP_AFTER: u64 = 460; // ticks of no interaction before the pet naps (~60s)

// creature palette: fixed, tasteful colors so the pet reads on any theme; the
// gauges use palette roles so their track/label blend into the dock
const BODY: &str = "#7fd1a6";
const BODY_SHADE: &str = "#5cb98a";
const BELLY: &str = "#d6f1e4";
const LINE: &str = "#243430";
const SHINE: &str = "#ffffff";
const CHEEK: &str = "#f3a6b0";
const HEART: &str = "#ef5d72";
const SPARK: &str = "#ffd166";
const FOOD: &str = "#83a06d";
const JOY: &str = "#6486a6";
const TRACK: &str = "ink3";
const LABEL: &str = "mute";

/// minimal json string escaper (the only json we emit is widget text)
fn push_escaped(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
}

fn push_coord(out: &mut String, value: f32) {
    if !(0.0..=1.0).contains(&value) || value.is_sign_negative() {
        write!(out, "{value:.4}").unwrap();
        return;
    }
    // f64 can represent the f32 significand times 10,000 exactly. Round
    // ties to even, just like the normal {:.4} formatter.
    let n = (f64::from(value) * 10_000.0).round_ties_even() as u16;
    let digits = [
        b'0' + (n / 10_000) as u8,
        b'.',
        b'0' + (n / 1_000 % 10) as u8,
        b'0' + (n / 100 % 10) as u8,
        b'0' + (n / 10 % 10) as u8,
        b'0' + (n % 10) as u8,
    ];
    out.push_str(std::str::from_utf8(&digits).unwrap());
}

fn push_rect(out: &mut String, x: f32, y: f32, w: f32, h: f32, color: &str) {
    out.push_str("{\"t\":\"rect\",\"x\":");
    push_coord(out, x);
    out.push_str(",\"y\":");
    push_coord(out, y);
    out.push_str(",\"w\":");
    push_coord(out, w);
    out.push_str(",\"h\":");
    push_coord(out, h);
    out.push_str(",\"color\":\"");
    out.push_str(color);
    out.push_str("\"},");
}

fn push_text(out: &mut String, x: f32, y: f32, text: &str, color: &str) {
    out.push_str("{\"t\":\"text\",\"x\":");
    push_coord(out, x);
    out.push_str(",\"y\":");
    push_coord(out, y);
    out.push_str(",\"text\":\"");
    push_escaped(out, text);
    out.push_str("\",\"color\":\"");
    out.push_str(color);
    out.push_str("\"},");
}

/// pull the host's api version out of a `hello` line without a json dependency
fn host_api_version(line: &str) -> u32 {
    let Some(i) = line.find("\"api_version\"") else {
        return 0;
    };
    line[i..]
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Mood {
    Excited,
    Petted,
    Sleepy,
    Hungry,
    Sad,
    Happy,
    Neutral,
}

impl Mood {
    fn ord(self) -> u64 {
        match self {
            Mood::Excited => 0,
            Mood::Petted => 1,
            Mood::Sleepy => 2,
            Mood::Hungry => 3,
            Mood::Sad => 4,
            Mood::Happy => 5,
            Mood::Neutral => 6,
        }
    }
    /// the short status word shown after the name in the card title
    fn word(self) -> &'static str {
        match self {
            Mood::Excited => "yay",
            Mood::Petted => "<3",
            Mood::Sleepy => "zzz",
            Mood::Hungry => "hungry",
            Mood::Sad => "glum",
            Mood::Happy => "happy",
            Mood::Neutral => "ok",
        }
    }
    /// the Tier-1 fallback face (ascii, no backslashes so it needs no escaping)
    fn face(self) -> &'static str {
        match self {
            Mood::Excited => "(^o^)",
            Mood::Petted => "(^.^)",
            Mood::Sleepy => "(-_-)",
            Mood::Hungry => "(o~o)",
            Mood::Sad => "(T_T)",
            Mood::Happy => "(^_^)",
            Mood::Neutral => "(._.)",
        }
    }
}

/// the pet's whole state. one mutex guards it; the tick thread and the stdin
/// reader both lock it, build a frame, then release it before touching stdout so
/// the two locks are never held at once
struct Pet {
    hunger: u8, // 0..=100, higher = hungrier (food gauge shows 100 - hunger)
    joy: u8,    // 0..=100
    frame: u64,
    blink_until: u64,
    next_blink: u64,
    action_at: u64,  // next frame an idle hop may start
    action_end: u64, // frame the current idle hop ends (0 = none)
    excite_end: u64, // frame a bell's excited reaction ends
    pet_end: u64,    // frame a focus/click reaction ends
    idle_since: u64, // last frame with an interaction, for the nap timer
    tier2: bool,
    rng: u64,
    last_sig: u64,
}

impl Pet {
    fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e3779b97f4a7c15)
            | 1;
        Pet {
            hunger: 20,
            joy: 80,
            frame: 0,
            blink_until: 0,
            next_blink: 16,
            action_at: 40,
            action_end: 0,
            excite_end: 0,
            pet_end: 0,
            idle_since: 0,
            tier2: false,
            rng: seed,
            last_sig: u64::MAX,
        }
    }

    fn rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }
    fn rand_range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.rand() % (hi - lo).max(1)
    }

    fn sleeping(&self) -> bool {
        self.frame.saturating_sub(self.idle_since) > NAP_AFTER && self.hunger < 80 && self.joy > 25
    }
    fn blinking(&self) -> bool {
        self.frame <= self.blink_until
    }
    fn mood(&self) -> Mood {
        if self.frame < self.excite_end {
            Mood::Excited
        } else if self.frame < self.pet_end {
            Mood::Petted
        } else if self.sleeping() {
            Mood::Sleepy
        } else if self.hunger >= 78 {
            Mood::Hungry
        } else if self.joy <= 25 {
            Mood::Sad
        } else if self.joy >= 68 {
            Mood::Happy
        } else {
            Mood::Neutral
        }
    }

    fn food_fill(&self) -> u8 {
        ((100u16.saturating_sub(self.hunger as u16) + 5) / 10).min(10) as u8
    }
    fn joy_fill(&self) -> u8 {
        ((self.joy as u16 + 5) / 10).min(10) as u8
    }

    /// vertical offset for the whole creature (positive = down), giving idle
    /// bob, an occasional hop, reaction bounces, and slow sleep breathing
    fn bob(&self) -> f32 {
        let f = self.frame;
        if f < self.excite_end {
            hop_curve(self.excite_end - f) * 1.3
        } else if f < self.pet_end {
            hop_curve(self.pet_end - f) * 0.7
        } else if self.action_end != 0 {
            hop_curve(self.action_end - f)
        } else if self.sleeping() {
            [0.0, 0.012, 0.022, 0.012][((f / 8) % 4) as usize]
        } else {
            [0.0, 0.010, 0.020, 0.010][((f / 6) % 4) as usize]
        }
    }

    /// animation phase for moods with a moving overlay (sparkles, hearts, zzz)
    fn overlay_phase(&self) -> u64 {
        match self.mood() {
            Mood::Excited | Mood::Petted | Mood::Sleepy => (self.frame / 4) % 4,
            _ => 0,
        }
    }

    /// a compact hash of everything currently visible, used to skip emitting a
    /// frame when nothing changed (so an idle pet doesn't keep the dock redrawing)
    fn sig(&self) -> u64 {
        let mut s = self.mood().ord() | ((self.food_fill() as u64) << 4) | ((self.joy_fill() as u64) << 9);
        if self.tier2 {
            let bobb = (((self.bob() + 0.1) * 200.0) as u64) & 0x3ff;
            s |= ((self.blinking() as u64) << 14) | (bobb << 16) | (self.overlay_phase() << 28);
        }
        s
    }

    /// advance one tick: drift stats, schedule blinks and idle hops, wake naps
    fn tick(&mut self) {
        self.frame += 1;
        let f = self.frame;
        if f % DECAY_EVERY == 0 {
            if self.sleeping() {
                self.hunger = (self.hunger + 1).min(100);
                self.joy = (self.joy + 1).min(100);
            } else {
                self.hunger = (self.hunger + 2).min(100);
                let mut j = self.joy.saturating_sub(1);
                if self.hunger >= 80 {
                    j = j.saturating_sub(1);
                }
                self.joy = j;
            }
        }
        // A hop can cross the start of a nap. Expire it even while asleep,
        // before bob() subtracts the current frame from its deadline.
        if self.action_end != 0 && f >= self.action_end {
            self.action_end = 0;
        }
        if self.sleeping() {
            return;
        }
        if f >= self.next_blink {
            self.blink_until = f + 1;
            self.next_blink = f + self.rand_range(18, 46);
        }
        if self.action_end == 0 && f >= self.action_at && f >= self.excite_end && f >= self.pet_end {
            self.action_end = f + 6;
            self.action_at = f + self.rand_range(48, 110);
        }
    }

    fn on_bell(&mut self) {
        self.joy = 100;
        self.hunger = self.hunger.saturating_sub(15);
        self.excite_end = self.frame + 14;
        self.idle_since = self.frame;
    }
    fn on_focus(&mut self) {
        self.joy = (self.joy + 5).min(100);
        self.pet_end = self.frame + 6;
        self.idle_since = self.frame;
    }
    fn on_pet(&mut self) {
        self.joy = (self.joy + 12).min(100);
        self.hunger = self.hunger.saturating_sub(10);
        self.pet_end = self.frame + 10;
        self.idle_since = self.frame;
    }

    fn widget_line(&self) -> String {
        if self.tier2 {
            self.v2_line()
        } else {
            self.v1_line()
        }
    }

    /// the Tier-1 fallback: a face plus two text bars
    fn v1_line(&self) -> String {
        let bar = |v: u8| {
            let filled = (v as usize).div_ceil(10);
            (0..10).map(|i| if i < filled { '#' } else { '.' }).collect::<String>()
        };
        let m = self.mood();
        format!(
            "{{\"t\":\"update_widget\",\"widget\":{{\"id\":\"pet\",\"title\":\"tama · {}\",\"lines\":[\"{}\",\"food {}\",\"joy  {}\"]}}}}\n",
            m.word(),
            m.face(),
            bar(100u8.saturating_sub(self.hunger)),
            bar(self.joy),
        )
    }

    /// the Tier-2 view: a pixel creature drawn from rects + text, plus two
    /// segmented gauges. coordinates are normalized 0..1 within the canvas box
    fn v2_line(&self) -> String {
        let mood = self.mood();
        // One frame is about 3 KiB. Write its commands into the wire buffer
        // directly rather than allocating and joining one String per primitive.
        let mut d = String::with_capacity(4096);
        write!(d, "{{\"t\":\"update_widget\",\"widget\":{{\"id\":\"pet\",\"title\":\"tama · {}\",\"lines\":[],\"canvas_h\":150,\"draw\":[", mood.word()).unwrap();
        macro_rules! rect {
            ($x:expr, $y:expr, $w:expr, $h:expr, $c:expr) => {
                push_rect(&mut d, $x, $y, $w, $h, $c)
            };
        }
        macro_rules! text {
            ($x:expr, $y:expr, $s:expr, $c:expr) => {
                push_text(&mut d, $x, $y, $s, $c)
            };
        }

        let dy = self.bob();
        let asleep = mood == Mood::Sleepy;
        let closed = asleep || self.blinking();
        let happy = matches!(mood, Mood::Happy | Mood::Excited | Mood::Petted);

        // ears
        rect!(0.40, 0.085 + dy, 0.06, 0.06, BODY);
        rect!(0.54, 0.085 + dy, 0.06, 0.06, BODY);
        rect!(0.415, 0.10 + dy, 0.03, 0.035, BELLY);
        rect!(0.555, 0.10 + dy, 0.03, 0.035, BELLY);
        // body (stacked slabs make a rounded blob), then belly highlight
        rect!(0.40, 0.12 + dy, 0.20, 0.07, BODY);
        rect!(0.345, 0.175 + dy, 0.31, 0.07, BODY);
        rect!(0.30, 0.235 + dy, 0.40, 0.20, BODY);
        rect!(0.335, 0.43 + dy, 0.33, 0.075, BODY);
        rect!(0.385, 0.50 + dy, 0.23, 0.05, BODY_SHADE);
        rect!(0.41, 0.31 + dy, 0.18, 0.14, BELLY);
        // feet
        rect!(0.40, 0.545 + dy, 0.07, 0.03, BODY_SHADE);
        rect!(0.53, 0.545 + dy, 0.07, 0.03, BODY_SHADE);

        // cheeks
        if happy {
            rect!(0.35, 0.35 + dy, 0.045, 0.03, CHEEK);
            rect!(0.605, 0.35 + dy, 0.045, 0.03, CHEEK);
        }
        // eyes
        if closed {
            rect!(0.405, 0.305 + dy, 0.06, 0.014, LINE);
            rect!(0.545, 0.305 + dy, 0.06, 0.014, LINE);
        } else {
            rect!(0.405, 0.265 + dy, 0.06, 0.08, LINE);
            rect!(0.545, 0.265 + dy, 0.06, 0.08, LINE);
            rect!(0.44, 0.277 + dy, 0.018, 0.022, SHINE);
            rect!(0.58, 0.277 + dy, 0.018, 0.022, SHINE);
        }
        // mouth, by mood
        match mood {
            Mood::Excited => {
                rect!(0.455, 0.40 + dy, 0.09, 0.055, LINE);
                rect!(0.475, 0.43 + dy, 0.05, 0.02, CHEEK);
            }
            Mood::Hungry => {
                rect!(0.46, 0.40 + dy, 0.08, 0.06, LINE);
            }
            Mood::Happy | Mood::Petted => {
                rect!(0.46, 0.425 + dy, 0.08, 0.014, LINE);
                rect!(0.445, 0.41 + dy, 0.02, 0.014, LINE);
                rect!(0.535, 0.41 + dy, 0.02, 0.014, LINE);
            }
            Mood::Sad => {
                rect!(0.46, 0.415 + dy, 0.08, 0.014, LINE);
                rect!(0.445, 0.43 + dy, 0.02, 0.014, LINE);
                rect!(0.535, 0.43 + dy, 0.02, 0.014, LINE);
                rect!(0.43, 0.34 + dy, 0.02, 0.03, JOY);
            }
            Mood::Sleepy => {
                rect!(0.485, 0.42 + dy, 0.03, 0.012, LINE);
            }
            Mood::Neutral => {
                rect!(0.47, 0.415 + dy, 0.06, 0.014, LINE);
            }
        }
        // animated overlays
        let p = self.overlay_phase();
        match mood {
            Mood::Excited => {
                if p % 2 == 0 {
                    text!(0.20, 0.10, "*", SPARK);
                    text!(0.72, 0.04, "*", SPARK);
                } else {
                    text!(0.74, 0.16, "+", SPARK);
                    text!(0.18, 0.22, "+", SPARK);
                }
                text!(0.62, 0.12_f32 - (p as f32) * 0.02, "<3", HEART);
            }
            Mood::Petted => {
                text!(0.60, 0.14_f32 - (p as f32) * 0.02, "<3", HEART);
            }
            Mood::Sleepy => {
                if p % 2 == 0 {
                    text!(0.64, 0.12, "z", LABEL);
                } else {
                    text!(0.70, 0.05, "Z", LABEL);
                }
            }
            _ => {}
        }

        // gauges: label + ten segments each
        let seg = |d: &mut String, y: f32, fill: u8, color: &str| {
            for i in 0..10u8 {
                let sx = 0.31 + (i as f32) * (0.045 + 0.013);
                let c = if i < fill { color } else { TRACK };
                push_rect(d, sx, y, 0.045, 0.05, c);
            }
        };
        text!(0.03, 0.69, "food", LABEL);
        seg(&mut d, 0.71, self.food_fill(), FOOD);
        text!(0.03, 0.85, "joy", LABEL);
        seg(&mut d, 0.87, self.joy_fill(), JOY);

        d.pop(); // Each primitive, including the final gauge segment, ends in a comma.
        d.push_str("]}}\n");
        d
    }
}

/// hop easing: given frames remaining in a 0..=6 hop, return the height (up is
/// negative). a quick rise and a soft landing
fn hop_curve(remaining: u64) -> f32 {
    match remaining {
        6 => -0.020,
        5 => -0.050,
        4 => -0.060,
        3 => -0.050,
        2 => -0.030,
        1 => -0.012,
        _ => 0.0,
    }
}

fn main() {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let pet = Arc::new(Mutex::new(Pet::new()));

    // announce ourselves and declare the widget once
    {
        let mut o = out.lock().unwrap();
        let _ = writeln!(o, "{{\"t\":\"ready\",\"name\":\"tamagotchi\",\"api_version\":2}}");
        let _ = writeln!(
            o,
            "{{\"t\":\"declare_widget\",\"widget\":{{\"id\":\"pet\",\"title\":\"tama\",\"lines\":[]}}}}"
        );
        let _ = o.flush();
    }

    // tick thread: animate + drift stats, emitting a frame only when the drawing
    // changes so an idle pet lets the terminal idle too
    {
        let (out, pet) = (out.clone(), pet.clone());
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(TICK_MS));
            let mut p = pet.lock().unwrap();
            p.tick();
            let sig = p.sig();
            if sig == p.last_sig {
                continue;
            }
            p.last_sig = sig;
            let line = p.widget_line();
            drop(p);
            let mut o = out.lock().unwrap();
            let _ = o.write_all(line.as_bytes());
            let _ = o.flush();
        });
    }

    // main thread: read host events line by line until stdin closes
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.contains("\"shutdown\"") {
            break;
        }
        // dependency-free: match on the event type substring. the protocol
        // guarantees one compact json object per line with a "t" tag
        let mut p = pet.lock().unwrap();
        let handled = if line.contains("\"hello\"") {
            p.tier2 = host_api_version(line) >= 2;
            true
        } else if line.contains("\"bell\"") {
            p.on_bell();
            true
        } else if line.contains("\"widget_clicked\"") {
            p.on_pet();
            true
        } else if line.contains("\"focus_changed\"") {
            p.on_focus();
            true
        } else {
            false
        };
        if handled {
            p.last_sig = p.sig();
            let l = p.widget_line();
            drop(p);
            let mut o = out.lock().unwrap();
            let _ = o.write_all(l.as_bytes());
            let _ = o.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_escapes_into_the_existing_frame() {
        let mut frame = String::from("prefix:");
        push_escaped(&mut frame, "a \"quote\"\\\nb");
        assert_eq!(frame, "prefix:a \\\"quote\\\"\\\\\\nb");
    }


    #[test]
    fn idle_hop_expires_during_a_nap() {
        let mut p = Pet::new();
        p.rng = 18; // a scheduled idle hop ends at tick 462, just after nap onset
        p.tier2 = true;
        for _ in 0..461 {
            p.tick();
        }
        assert!(p.sleeping());
        assert_eq!(p.action_end, 462);
        assert_eq!(p.bob(), hop_curve(1));
        for _ in 462..=480 {
            p.tick();
            assert!(p.sleeping());
            assert_eq!(p.bob(), [0.0, 0.012, 0.022, 0.012][((p.frame / 8) % 4) as usize]);
            assert_eq!(p.action_end, 0);
        }
    }

    #[test]
    fn decimal_coordinates_match_rust_formatting_at_rounding_boundaries() {
        let mut actual = String::new();
        let mut check = |value: f32| {
            actual.clear();
            push_coord(&mut actual, value);
            assert_eq!(actual, format!("{value:.4}"), "input {value:?}");
        };
        for decimal in 0..10_000 {
            let halfway = ((f64::from(decimal) + 0.5) / 10_000.0) as f32;
            for bits in halfway.to_bits() - 2..=halfway.to_bits() + 2 {
                check(f32::from_bits(bits));
            }
        }
        for value in [0.0, -0.0, 1.0, -0.01, 1.2, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            check(value);
        }
    }

    #[test]
    fn tier2_wire_frames_match_the_existing_renderer() {
        // Representative neutral, happy, hungry, glum, sleeping, excited and
        // petted poses. Fingerprints include every primitive, both gauges, the
        // protocol envelope and its newline terminator.
        let cases = [
            (45, 54, 4, 0), (10, 85, 7, 0), (95, 63, 24, 0),
            (24, 15, 98, 0), (50, 44, 500, 0), (40, 58, 28, 1),
            (20, 67, 21, 2),
        ];
        let expected = [
            0x8191cbce0968a3be, 0x77a692da2ed8c096, 0x7c44f0dc0aa49d07,
            0x91e8a8a644683e28, 0xa10f532818bf2e9d, 0x3daabbe7118e72ef,
            0x3bbfccd5aa64be86,
        ];
        for ((hunger, joy, frame, reaction), hash) in cases.into_iter().zip(expected) {
            let mut p = Pet::new();
            p.tier2 = true;
            p.hunger = hunger;
            p.joy = joy;
            p.frame = frame;
            p.blink_until = 7;
            match reaction {
                1 => p.on_bell(),
                2 => p.on_pet(),
                _ => {}
            }
            let line = p.widget_line();
            let fingerprint = line.bytes().fold(0xcbf29ce484222325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
            assert_eq!(fingerprint, hash, "frame {frame}");
        }
    }
}
