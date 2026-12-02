//! A real USB mouse that windows-link drives over a serial line, and the click,
//! drag and wheel requests the API turns into it.
//!
//! Programs running as administrator ignore input that a normal process
//! injects (`SendInput`), but take input from a mouse. A small board (an
//! RP2350 running `firmware/mouse`) is such a mouse, and also a serial port
//! that takes one command per line:
//!
//! - `?` answers `windows-link mouse <version>`, to find the board among ports;
//! - `W <n>` turns the wheel `n` notches (negative scrolls down) and answers `ok`;
//! - `B <mask>` holds down the buttons of `mask` (1 left, 2 right, 4 middle) and
//!   lets the others go, and answers `ok`. The board lets go by itself when no
//!   command follows for a few seconds;
//! - `M <x> <y>` moves the mouse `x` counts to the right and `y` down (each -127 to
//!   127) and answers `ok`.
//!
//! The board also takes the cursor to the point, as a hand moves a mouse: fast at first,
//! slower as it closes in (`step_toward`), and from monitor to monitor where a mouse
//! gets through (`heading`). `SetCursorPos` would not do: while a program run as
//! administrator is at the front, it leaves the cursor where it is (measured on
//! 2026-11-18 with Blue Archive). The cursor stays where the board took it.

#[cfg(windows)]
pub mod windows;

use serde::Deserialize;

/// What the board answers to `?`, followed by its version.
pub const GREETING: &str = "windows-link mouse";
/// Most notches one request may turn.
pub const MAX_NOTCHES: i32 = 20;
/// Most presses one click request may make (a double click).
pub const MAX_CLICKS: u8 = 2;

/// The command line that turns the wheel.
pub fn wheel_command(notches: i32) -> String {
    format!("W {notches}\n")
}

/// The command line that holds down the buttons of `mask` and lets the others go.
pub fn buttons_command(mask: u8) -> String {
    format!("B {mask}\n")
}

/// Most counts the board moves at once along an axis.
pub const MAX_MOVE: i32 = 127;

/// The command line that moves the mouse `counts` to the right and down.
pub fn move_command(counts: (i32, i32)) -> String {
    format!("M {} {}\n", counts.0, counts.1)
}

/// How many pixels the cursor goes for a count the board moves, along each axis, as
/// measured so far. Windows takes the cursor as many pixels a count as the scale of the
/// monitor it is on (1.25 at 125 %, 1 at 100 %; measured on 2026-12-02), and the user's
/// pointer settings change it too.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pace {
    pub x: f64,
    pub y: f64,
}

impl Default for Pace {
    fn default() -> Self {
        Self { x: 1.0, y: 1.0 }
    }
}

impl Pace {
    /// One odd reading must not throw the next steps far off.
    const SLOWEST: f64 = 0.25;
    const FASTEST: f64 = 8.0;

    /// The pace after the board moved `sent` counts and the cursor went `went` pixels.
    /// Nothing is learnt along an axis that was not moved, where the cursor stayed (a
    /// screen edge) or where it went the other way (the user's hand on the mouse).
    #[must_use]
    pub fn after(self, sent: (i32, i32), went: (i32, i32)) -> Self {
        let learn = |pace: f64, sent: i32, went: i32| {
            if sent != 0 && went != 0 && (sent > 0) == (went > 0) {
                (f64::from(went) / f64::from(sent)).clamp(Self::SLOWEST, Self::FASTEST)
            } else {
                pace
            }
        };
        Self {
            x: learn(self.x, sent.0, went.0),
            y: learn(self.y, sent.1, went.1),
        }
    }
}

/// The counts that take the cursor half the way from `cursor` to `target` at `pace`: one
/// count for the last pixels, and none once there.
///
/// Half the way each time, the cursor is fast far from the point and slows down as it
/// closes in, as a hand moves a mouse. And where a count takes the cursor up to twice
/// as far as known (the first step on a monitor of another scale), the step still ends
/// short of the point: steps as long as the whole way went past it and came back, to
/// and fro along a drag (measured on 2026-12-02).
#[allow(
    clippy::cast_possible_truncation,
    reason = "a way across the screen, in counts, fits in i32"
)]
pub fn step_toward(cursor: (i32, i32), target: (i32, i32), pace: Pace) -> (i32, i32) {
    let along = |from: i32, to: i32, pace: f64| {
        let left = to - from;
        let counts = (f64::from(left) / pace / 2.0).round() as i32;
        // The last pixels still take a count.
        if counts == 0 { left.signum() } else { counts }
    };
    (
        along(cursor.0, target.0, pace.x),
        along(cursor.1, target.1, pace.y),
    )
}

/// The board's moves that make up a step of `counts`: as few as reach that far, alike,
/// sent back to back.
pub fn strides(counts: (i32, i32)) -> Vec<(i32, i32)> {
    let moves = (counts.0.abs().max(counts.1.abs()) + MAX_MOVE - 1) / MAX_MOVE;
    let part = |counts: i32, stride: i32| counts * (stride + 1) / moves - counts * stride / moves;
    (0..moves)
        .map(|stride| (part(counts.0, stride), part(counts.1, stride)))
        .collect()
}

/// A monitor's place on the desktop, in pixels; `right` and `bottom` are the first
/// pixels past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// How far from a monitor's corners the cursor leaves the monitor. Within six pixels of
/// a corner Windows let no move out, not even one along a single axis (measured on
/// 2026-12-02 at a monitor shown at 100 %); the rest is room for larger scales.
const CORNER: i32 = 24;

/// The way out of the cursor's monitor into the next one on the way to the point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seam {
    /// The next monitor is to the left or right: the cursor leaves along x.
    sideways: bool,
    /// The last pixel of the cursor's monitor on the way out, along that axis.
    edge: i32,
    /// Which way out is along that axis: -1 or 1.
    out: i32,
    /// The stretch of the seam to leave through, along the other axis: clear of both
    /// monitors' corners.
    gate: (i32, i32),
}

impl Seam {
    /// The point to head for on `next`, the monitor past the seam, on the way to
    /// `target`: well inside the gate, so a step that ends at the gate's rim may still
    /// leave through it.
    fn aim(self, next: Screen, target: (i32, i32)) -> (i32, i32) {
        let (first, last) = (self.gate.0 + CORNER, self.gate.1 - CORNER);
        let along = |target: i32| {
            if first <= last {
                target.clamp(first, last)
            } else {
                i32::midpoint(self.gate.0, self.gate.1)
            }
        };
        if self.sideways {
            (target.0.clamp(next.left, next.right - 1), along(target.1))
        } else {
            (along(target.0), target.1.clamp(next.top, next.bottom - 1))
        }
    }

    /// `step` kept inside the cursor's monitor, unless the cursor is at the gate.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "pixels to a monitor's edge, in counts, fit in i32"
    )]
    fn hold(self, cursor: (i32, i32), step: (i32, i32), pace: Pace) -> (i32, i32) {
        let (along, at, counts, pace) = if self.sideways {
            (cursor.1, cursor.0, step.0, pace.x)
        } else {
            (cursor.0, cursor.1, step.1, pace.y)
        };
        if (self.gate.0..=self.gate.1).contains(&along) {
            return step;
        }
        let room = (f64::from((self.edge - at) * self.out) / pace).floor() as i32;
        let counts = (counts * self.out).min(room) * self.out;
        if self.sideways {
            (counts, step.1)
        } else {
            (step.0, counts)
        }
    }
}

impl Screen {
    fn holds(self, (x, y): (i32, i32)) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    /// The way out of this monitor into `next`, when their edges touch.
    fn seam(self, next: Self) -> Option<Seam> {
        // The part of the seam both monitors share, from `from` to before `end`.
        let gate = |from: i32, end: i32| {
            let (first, last) = (from + CORNER, end - 1 - CORNER);
            let middle = i32::midpoint(from, end - 1);
            (from < end).then_some(if first <= last {
                (first, last)
            } else {
                (middle, middle)
            })
        };
        let sideways = |edge: i32, out: i32| {
            gate(self.top.max(next.top), self.bottom.min(next.bottom)).map(|gate| Seam {
                sideways: true,
                edge,
                out,
                gate,
            })
        };
        let upright = |edge: i32, out: i32| {
            gate(self.left.max(next.left), self.right.min(next.right)).map(|gate| Seam {
                sideways: false,
                edge,
                out,
                gate,
            })
        };
        if next.left == self.right {
            sideways(self.right - 1, 1)
        } else if next.right == self.left {
            sideways(self.left, -1)
        } else if next.top == self.bottom {
            upright(self.bottom - 1, 1)
        } else if next.bottom == self.top {
            upright(self.top, -1)
        } else {
            None
        }
    }
}

/// Where the cursor heads next on its way to a point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heading {
    /// The point itself, or a point on the next monitor on the way to it.
    pub aim: (i32, i32),
    seam: Option<Seam>,
}

/// Where the cursor heads from `cursor` to get to `target` over the monitors `screens`:
/// straight for the point on its own monitor, and else for the next monitor on the way,
/// through the part of their seam that is clear of corners.
///
/// A real mouse does not cross monitors as freely as `SetCursorPos` puts the cursor: a
/// move that ends past the cursor's monitor both ways (up and to the right, say) is cut
/// at that monitor's corner, though another monitor is there, and the corner then holds
/// the cursor (measured on 2026-12-02: the press that never arrived stopped where three
/// monitors meet). A move that ends past the monitor one way only goes through.
pub fn heading(cursor: (i32, i32), target: (i32, i32), screens: &[Screen]) -> Heading {
    let straight = Heading {
        aim: target,
        seam: None,
    };
    let on = |point| screens.iter().position(|screen| screen.holds(point));
    let (Some(here), Some(there)) = (on(cursor), on(target)) else {
        return straight;
    };
    // How many monitors each one is from the point's.
    let mut hops: Vec<Option<u32>> = vec![None; screens.len()];
    hops[there] = Some(0);
    let mut reached = vec![there];
    let mut looked = 0;
    while let Some(&at) = reached.get(looked) {
        looked += 1;
        for (index, screen) in screens.iter().enumerate() {
            if hops[index].is_none() && screen.seam(screens[at]).is_some() {
                hops[index] = hops[at].map(|hops| hops + 1);
                reached.push(index);
            }
        }
    }
    // Of the monitors next to the cursor's and one nearer the point's, the one the way
    // is shortest through.
    let from_here = hops[here];
    let length =
        |from: (i32, i32), to: (i32, i32)| f64::from(to.0 - from.0).hypot(f64::from(to.1 - from.1));
    let through = |aim| length(cursor, aim) + length(aim, target);
    screens
        .iter()
        .zip(&hops)
        .filter(|(_, hops)| hops.is_some() && hops.map(|hops| hops + 1) == from_here)
        .filter_map(|(&next, _)| {
            let seam = screens[here].seam(next)?;
            Some(Heading {
                aim: seam.aim(next, target),
                seam: Some(seam),
            })
        })
        .min_by(|a, b| through(a.aim).total_cmp(&through(b.aim)))
        .unwrap_or(straight)
}

/// How the board closes in on a point: the pace learnt so far, the most counts a step
/// takes along its longer side and, along each axis, the most it may still take.
///
/// A step that goes past the point halves what later steps may take along that axis,
/// down to the one count that goes no farther than a pixel or two: where short moves
/// speed up, steps sized by the last pace alone go past the point and fall short of it
/// in turn (measured on 2026-11-18).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Approach {
    pace: Pace,
    reach: i32,
    most: (i32, i32),
}

impl Default for Approach {
    fn default() -> Self {
        Self::within(Self::FAR)
    }
}

impl Approach {
    /// A free step: eight moves back to back, which the board takes in about 50 ms
    /// (measured on 2026-12-02). The cursor is not looked at meanwhile.
    const FAR: i32 = MAX_MOVE * 8;
    /// A step with a button held: one short move, so a drag goes at a hand's speed and
    /// the program under it sees the cursor all along the way.
    const HELD: i32 = 32;

    fn within(reach: i32) -> Self {
        Self {
            pace: Pace::default(),
            reach,
            most: (reach, reach),
        }
    }

    /// The approach of a drag, while a button is held.
    pub fn held() -> Self {
        Self::within(Self::HELD)
    }

    /// The counts of the board's next step from `cursor`, heading as `heading` says.
    pub fn step(self, cursor: (i32, i32), heading: &Heading) -> (i32, i32) {
        let (x, y) = step_toward(cursor, heading.aim, self.pace);
        // A step cut short keeps its direction.
        let longer = x.abs().max(y.abs());
        let within = |counts: i32, most: i32| {
            let counts = if longer > self.reach {
                (counts * self.reach + longer / 2 * counts.signum()) / longer
            } else {
                counts
            };
            counts.clamp(-most, most)
        };
        let step = (within(x, self.most.0), within(y, self.most.1));
        heading
            .seam
            .map_or(step, |seam| seam.hold(cursor, step, self.pace))
    }

    /// The approach after the board moved `sent` counts with `left` pixels to go, and
    /// the cursor went `went` pixels.
    #[must_use]
    pub fn after(self, sent: (i32, i32), left: (i32, i32), went: (i32, i32)) -> Self {
        let most = |most: i32, sent: i32, left: i32, went: i32| {
            let past = sent != 0 && (sent > 0) == (went > 0) && went.abs() > left.abs();
            if past { (sent.abs() / 2).max(1) } else { most }
        };
        Self {
            pace: self.pace.after(sent, went),
            reach: self.reach,
            most: (
                most(self.most.0, sent.0, left.0, went.0),
                most(self.most.1, sent.1, left.1, went.1),
            ),
        }
    }
}

/// What the board answered to a command.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Done,
    /// The board read the command and would not do it (older firmware, say), with why.
    Refused(String),
    /// Nothing, or not an answer: the port may not be the board any more.
    Unclear,
}

/// Read the board's answer line.
pub fn reply(line: &str) -> Reply {
    let line = line.trim();
    if line == "ok" {
        Reply::Done
    } else if let Some(why) = line.strip_prefix("error ") {
        Reply::Refused(why.to_owned())
    } else {
        Reply::Unclear
    }
}

/// The point of a client area `size` wide and high at fractions `x` and `y` of it; the
/// far edge is the last pixel inside.
#[allow(
    clippy::cast_possible_truncation,
    reason = "x and y are fractions of the client size, which fits in i32"
)]
pub fn in_client(size: (i32, i32), x: f64, y: f64) -> (i32, i32) {
    let along = |extent: i32, part: f64| {
        ((f64::from(extent) * part).round() as i32)
            .min(extent - 1)
            .max(0)
    };
    (along(size.0, x), along(size.1, y))
}

/// Whether a line read from a port is the board's greeting.
pub fn is_greeting(line: &str) -> bool {
    line.trim()
        .strip_prefix(GREETING)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// USB vendor IDs of boards that may run the mouse firmware: Raspberry Pi
/// (RP2040/RP2350 boards such as Waveshare's) and Adafruit (`CircuitPython`).
pub const VENDORS: [u16; 2] = [0x2E8A, 0x239A];

/// Serial ports worth asking for the greeting: USB ports of those vendors, so
/// unrelated devices are never written to.
pub fn candidate_ports(ports: &[(String, Option<u16>)]) -> Vec<String> {
    ports
        .iter()
        .filter(|(_, vendor)| vendor.is_some_and(|v| VENDORS.contains(&v)))
        .map(|(name, _)| name.clone())
        .collect()
}

/// A button of the mouse, as the API names it.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl MouseButton {
    /// The button's bit in the board's `B` command.
    pub fn mask(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

/// What the mouse does at a point of a program's window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Motion {
    /// Turn the wheel (negative scrolls down).
    Wheel { notches: i32 },
    /// Press and let go `count` times.
    Click { button: MouseButton, count: u8 },
    /// Press, move to another point of the window and let go there.
    Drag {
        to_x: f64,
        to_y: f64,
        button: MouseButton,
    },
}

/// A request for the mouse: in which program's window (`process`, the file name of a
/// running program such as `BlueArchive.exe`), where in it (fractions of its client
/// area) and what to do there.
///
/// The one who asks names the program. The board is a real mouse, with a mouse's reach;
/// the server does not narrow it to the programs of its configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub process: String,
    pub x: f64,
    pub y: f64,
    pub motion: Motion,
}

/// `POST /mouse/wheel`: in which program's window, where in it and how many notches.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WheelRequest {
    pub process: String,
    pub x: f64,
    pub y: f64,
    pub notches: i32,
}

/// `POST /mouse/click`: in which program's window, where in it, and which button how
/// often (the left one once unless told).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ClickRequest {
    pub process: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub button: MouseButton,
    #[serde(default = "once")]
    pub count: u8,
}

fn once() -> u8 {
    1
}

/// `POST /mouse/drag`: in which program's window, from where to where in it, with which
/// button held (the left one unless told).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct DragRequest {
    pub process: String,
    pub x: f64,
    pub y: f64,
    pub to_x: f64,
    pub to_y: f64,
    #[serde(default)]
    pub button: MouseButton,
}

impl From<WheelRequest> for Ask {
    fn from(wheel: WheelRequest) -> Self {
        Self {
            process: wheel.process,
            x: wheel.x,
            y: wheel.y,
            motion: Motion::Wheel {
                notches: wheel.notches,
            },
        }
    }
}

impl From<ClickRequest> for Ask {
    fn from(click: ClickRequest) -> Self {
        Self {
            process: click.process,
            x: click.x,
            y: click.y,
            motion: Motion::Click {
                button: click.button,
                count: click.count,
            },
        }
    }
}

impl From<DragRequest> for Ask {
    fn from(drag: DragRequest) -> Self {
        Self {
            process: drag.process,
            x: drag.x,
            y: drag.y,
            motion: Motion::Drag {
                to_x: drag.to_x,
                to_y: drag.to_y,
                button: drag.button,
            },
        }
    }
}

/// A checked request for one program's window.
#[derive(Debug, Clone, PartialEq)]
pub struct Gesture {
    pub process: String,
    pub x: f64,
    pub y: f64,
    pub motion: Motion,
}

#[derive(Debug, PartialEq)]
pub enum PlanError {
    /// An `automation.hold` button is on: the user is using the PC.
    Held,
    Invalid(String),
}

/// Check a request for the mouse before anything moves.
pub fn plan(ask: impl Into<Ask>, held: bool) -> Result<Gesture, PlanError> {
    if held {
        return Err(PlanError::Held);
    }
    let Ask {
        process,
        x,
        y,
        motion,
    } = ask.into();
    // Running programs are told apart by file name, so a path would match none.
    let process = process.trim();
    if process.is_empty() || process.contains(['/', '\\', ':']) {
        return Err(PlanError::Invalid(
            "process must be the file name of a running program, such as BlueArchive.exe".into(),
        ));
    }
    let inside = |x: f64, y: f64| (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y);
    if !inside(x, y) {
        return Err(PlanError::Invalid("x and y must be between 0 and 1".into()));
    }
    match motion {
        Motion::Wheel { notches } if notches == 0 || notches.abs() > MAX_NOTCHES => {
            return Err(PlanError::Invalid(format!(
                "notches must be 1 to {MAX_NOTCHES} in either direction"
            )));
        }
        Motion::Click { count, .. } if count == 0 || count > MAX_CLICKS => {
            return Err(PlanError::Invalid(format!(
                "count must be 1 to {MAX_CLICKS}"
            )));
        }
        Motion::Drag { to_x, to_y, .. } if !inside(to_x, to_y) => {
            return Err(PlanError::Invalid(
                "to_x and to_y must be between 0 and 1".into(),
            ));
        }
        _ => {}
    }
    Ok(Gesture {
        process: process.to_owned(),
        x,
        y,
        motion,
    })
}

#[derive(Debug, PartialEq)]
pub enum MouseError {
    /// No board answers on any port.
    NoMouse,
    /// The program has no window to bring forward.
    NoWindow,
    /// Something else covers the point in the window.
    Covered,
    Failed(String),
}

/// Brings a program's window forward, takes the cursor to a point of it and clicks,
/// drags or turns the wheel there, all with the mouse board. The cursor stays there.
pub trait Pointer: Send + Sync + 'static {
    fn act(&self, gesture: &Gesture) -> Result<(), MouseError>;
}

/// Without a board, every request answers that there is no mouse.
pub struct NoMouse;

impl Pointer for NoMouse {
    fn act(&self, _: &Gesture) -> Result<(), MouseError> {
        Err(MouseError::NoMouse)
    }
}

#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::{Gesture, MouseError, Pointer};

    /// Records what the mouse was asked to do, or fails with `error` when set.
    #[derive(Default)]
    pub struct FakePointer {
        pub done: Mutex<Vec<Gesture>>,
        pub error: Mutex<Option<MouseError>>,
    }

    impl Pointer for FakePointer {
        fn act(&self, gesture: &Gesture) -> Result<(), MouseError> {
            if let Some(error) = self.error.lock().unwrap().take() {
                return Err(error);
            }
            self.done.lock().unwrap().push(gesture.clone());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem;

    use super::{
        Approach, ClickRequest, DragRequest, MAX_MOVE, Motion, MouseButton, Pace, PlanError, Reply,
        Screen, WheelRequest, buttons_command, candidate_ports, heading, in_client, is_greeting,
        move_command, plan, reply, step_toward, strides, wheel_command,
    };

    #[test]
    fn a_wheel_command_is_one_line() {
        assert_eq!(wheel_command(-3), "W -3\n");
        assert_eq!(wheel_command(2), "W 2\n");
    }

    #[test]
    fn a_buttons_command_tells_which_buttons_are_down() {
        assert_eq!(buttons_command(MouseButton::Left.mask()), "B 1\n");
        assert_eq!(buttons_command(MouseButton::Right.mask()), "B 2\n");
        assert_eq!(buttons_command(MouseButton::Middle.mask()), "B 4\n");
        assert_eq!(buttons_command(0), "B 0\n", "all let go");
    }

    #[test]
    fn a_move_command_tells_how_far_right_and_down() {
        assert_eq!(move_command((127, -3)), "M 127 -3\n");
        assert_eq!(move_command((0, 1)), "M 0 1\n");
    }

    #[test]
    fn a_step_takes_the_cursor_half_the_way_to_the_point() {
        let even = Pace::default();
        assert_eq!(step_toward((100, 100), (100, 100), even), (0, 0), "there");
        assert_eq!(step_toward((0, 0), (40, -24), even), (20, -12));
        assert_eq!(step_toward((-1262, 1410), (720, 78), even), (991, -666));
        // Windows takes the cursor 1.25 pixels a count on a monitor at 125 %.
        let scaled = Pace { x: 1.25, y: 1.25 };
        assert_eq!(step_toward((0, 0), (100, -50), scaled), (40, -20));
        assert_eq!(
            step_toward((0, 0), (1, -1), scaled),
            (1, -1),
            "the last pixel still takes a count"
        );
        assert_eq!(
            step_toward((5, 0), (5, 9), scaled),
            (0, 4),
            "one axis at rest"
        );
    }

    #[test]
    fn a_long_step_is_the_boards_moves_back_to_back() {
        assert_eq!(strides((0, 0)), []);
        assert_eq!(strides((40, -3)), [(40, -3)]);
        assert_eq!(strides((127, -127)), [(127, -127)]);
        assert_eq!(strides((128, 0)), [(64, 0), (64, 0)]);
        assert_eq!(strides((-300, 10)), [(-100, 3), (-100, 3), (-100, 4)]);
        for counts in [(1016, -999), (-1, 1016), (700, 0), (129, 255)] {
            let moves = strides(counts);
            let sum = moves
                .iter()
                .fold((0, 0), |sum, m| (sum.0 + m.0, sum.1 + m.1));
            assert_eq!(sum, counts);
            assert!(
                moves
                    .iter()
                    .all(|m| m.0.abs() <= MAX_MOVE && m.1.abs() <= MAX_MOVE),
                "{moves:?}"
            );
        }
    }

    #[test]
    fn the_pace_is_learnt_from_how_far_the_cursor_went() {
        let pace = Pace::default().after((127, -50), (381, -75));
        assert_eq!(pace, Pace { x: 3.0, y: 1.5 });
        // Nothing is learnt along an axis that was not moved, where the cursor stayed
        // (a screen edge) or where it went the other way (the user's hand).
        assert_eq!(pace.after((0, 10), (4, 0)), pace);
        assert_eq!(pace.after((10, 10), (-20, 15)), Pace { x: 3.0, y: 1.5 });
        // An odd reading does not throw the next steps far off.
        let wild = Pace::default().after((1, 1), (500, 0));
        assert_eq!(wild, Pace { x: 8.0, y: 1.0 });
        let slow = Pace::default().after((100, 1), (1, 1));
        assert_eq!(slow, Pace { x: 0.25, y: 1.0 });
    }

    /// A cursor as Windows moves it with pointer acceleration: fast moves go farther a
    /// count than slow ones, and the screen ends at its edges.
    fn glide_by(cursor: (i32, i32), counts: (i32, i32)) -> (i32, i32) {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "pixels on a screen fit in i32"
        )]
        let along = |count: i32| {
            let speed = 0.6 + f64::from(count.abs()) / 40.0;
            (f64::from(count) * speed).round() as i32
        };
        (
            (cursor.0 + along(counts.0)).clamp(-2560, 2559),
            (cursor.1 + along(counts.1)).clamp(0, 1439),
        )
    }

    /// Where the cursor is after each step of `approach` from `start` to `target` over
    /// `screens`, as the board's driver takes them; `moved` takes the cursor and the
    /// counts of one move of the board, and gives where the cursor went.
    fn walked(
        approach: Approach,
        start: (i32, i32),
        target: (i32, i32),
        screens: &[Screen],
        mut moved: impl FnMut((i32, i32), (i32, i32)) -> (i32, i32),
    ) -> Vec<(i32, i32)> {
        let (mut cursor, mut approach, mut way) = (start, approach, vec![]);
        while cursor != target {
            let heading = heading(cursor, target, screens);
            let step = approach.step(cursor, &heading);
            let now = strides(step).into_iter().fold(cursor, &mut moved);
            let left = (heading.aim.0 - cursor.0, heading.aim.1 - cursor.1);
            approach = approach.after(step, left, (now.0 - cursor.0, now.1 - cursor.1));
            cursor = now;
            way.push(cursor);
            assert!(way.len() < 80, "{start:?} to {target:?} does not settle");
        }
        way
    }

    /// The same on one screen, saying only where the cursor ends.
    fn approached(
        start: (i32, i32),
        target: (i32, i32),
        moved: impl FnMut((i32, i32), (i32, i32)) -> (i32, i32),
    ) -> (i32, i32) {
        walked(Approach::default(), start, target, &[], moved)
            .last()
            .copied()
            .unwrap_or(start)
    }

    #[test]
    fn an_approach_brings_a_speeding_cursor_onto_the_target() {
        for (start, target) in [
            ((-1262, 1410), (720, 78)),
            ((720, 78), (-1262, 1410)),
            ((100, 100), (103, 99)),
            ((0, 0), (2559, 1439)),
            ((2000, 700), (2000, 20)),
        ] {
            assert_eq!(approached(start, target, glide_by), target);
        }
    }

    /// A cursor under a steep pointer curve, as taken for the game PC's on 2026-11-18: a
    /// move of two counts took it about a pixel and one of four counts took it five. The
    /// part of a pixel a move leaves over counts toward the next move.
    struct SteepCursor {
        at: (f64, f64),
    }

    impl SteepCursor {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "pixels on a screen fit in i32"
        )]
        fn moved(&mut self, counts: (i32, i32)) -> (i32, i32) {
            let along = |count: i32| {
                let gain = match count.abs() {
                    0..=2 => 0.6,
                    3 => 0.9,
                    _ => 1.25,
                };
                f64::from(count) * gain
            };
            self.at.0 += along(counts.0);
            self.at.1 += along(counts.1);
            (self.at.0.floor() as i32, self.at.1.floor() as i32)
        }
    }

    #[test]
    fn an_approach_settles_where_short_moves_speed_up_steeply() {
        // Thirty short ways down a list, one after another.
        let from = (957, 571);
        let mut cursor = SteepCursor {
            at: (f64::from(from.0), f64::from(from.1)),
        };
        let mut at = from;
        for hop in 1..=30 {
            let point = (957, 571 + 427 * hop / 30);
            at = approached(at, point, |_, step| cursor.moved(step));
            assert_eq!(at, point);
        }
    }

    fn screen(left: i32, top: i32, right: i32, bottom: i32) -> Screen {
        Screen {
            left,
            top,
            right,
            bottom,
        }
    }

    /// The cursor as Windows moved it over the game PC's four monitors (measured on
    /// 2026-12-02 with the board): a count takes it as many pixels as the scale of the
    /// monitor it is on; a move that ends past that monitor both ways is cut at the
    /// monitor's corner, though another monitor is there; and within six pixels of a
    /// corner no move leaves the monitor.
    struct Desk {
        screens: Vec<(Screen, f64)>,
        at: (i32, i32),
    }

    impl Desk {
        const SNAG: i32 = 6;

        fn game_pc(at: (i32, i32)) -> Self {
            Self {
                screens: vec![
                    (screen(0, 0, 2560, 1440), 1.25),
                    (screen(1920, 1440, 3840, 2720), 1.25),
                    (screen(0, 1440, 1920, 2520), 1.0),
                    (screen(-1600, -51, 0, 2509), 1.25),
                ],
                at,
            }
        }

        fn screens(&self) -> Vec<Screen> {
            self.screens.iter().map(|(screen, _)| *screen).collect()
        }

        #[allow(
            clippy::cast_possible_truncation,
            reason = "pixels on a screen fit in i32"
        )]
        fn moved(&mut self, counts: (i32, i32)) -> (i32, i32) {
            let (here, scale) = *self
                .screens
                .iter()
                .find(|(screen, _)| screen.holds(self.at))
                .expect("the cursor is on a monitor");
            let pixels = |count: i32| (f64::from(count) * scale).round() as i32;
            let to = (self.at.0 + pixels(counts.0), self.at.1 + pixels(counts.1));
            let out = (
                !(here.left..here.right).contains(&to.0),
                !(here.top..here.bottom).contains(&to.1),
            );
            let near_a_corner =
                |at: i32, from: i32, end: i32| at - from < Self::SNAG || end - 1 - at < Self::SNAG;
            let on_a_monitor = self.screens.iter().any(|(screen, _)| screen.holds(to));
            let leaves = match out {
                (false, false) => true,
                (true, true) => false,
                (true, false) => {
                    on_a_monitor
                        && !near_a_corner(self.at.1, here.top, here.bottom)
                        && !near_a_corner(to.1, here.top, here.bottom)
                }
                (false, true) => {
                    on_a_monitor
                        && !near_a_corner(self.at.0, here.left, here.right)
                        && !near_a_corner(to.0, here.left, here.right)
                }
            };
            self.at = if leaves {
                to
            } else {
                (
                    to.0.clamp(here.left, here.right - 1),
                    to.1.clamp(here.top, here.bottom - 1),
                )
            };
            self.at
        }
    }

    /// The way of `approach` over the game PC's monitors.
    fn over_the_desk(approach: Approach, start: (i32, i32), target: (i32, i32)) -> Vec<(i32, i32)> {
        let mut desk = Desk::game_pc(start);
        let screens = desk.screens();
        walked(approach, start, target, &screens, |_, stride| {
            desk.moved(stride)
        })
    }

    #[test]
    fn the_cursor_gets_past_the_place_where_three_monitors_meet() {
        // The press that failed five times on 2026-12-02: from the user's cursor on the
        // lower left monitor to a button on the right of the main one.
        let way = over_the_desk(Approach::default(), (954, 2356), (2269, 338));
        assert_eq!(way.last(), Some(&(2269, 338)));
        assert!(way.len() < 25, "{} steps", way.len());
    }

    #[test]
    fn the_cursor_gets_from_any_monitor_to_any_other() {
        // On each monitor: its middle, a corner that holds the cursor, and a point by a seam.
        let points = [
            (1280, 720),
            (2559, 1439),
            (2269, 338),
            (1925, 1430),
            (2880, 2080),
            (1920, 1440),
            (3839, 2719),
            (960, 1980),
            (1919, 1440),
            (0, 1440),
            (954, 2356),
            (-800, 1200),
            (-1, 1440),
            (-1600, -51),
        ];
        for start in points {
            for target in points {
                let way = over_the_desk(Approach::default(), start, target);
                assert_eq!(
                    way.last().copied().unwrap_or(start),
                    target,
                    "from {start:?}"
                );
            }
        }
    }

    #[test]
    fn the_cursor_heads_for_the_point_on_its_monitor_and_else_for_the_way_out() {
        let screens = Desk::game_pc((0, 0)).screens();
        // The point is on the cursor's monitor: straight there, also beside a seam.
        assert_eq!(heading((100, 100), (2269, 338), &screens).aim, (2269, 338));
        // To the monitor above: for the point, as far as the seam is clear of corners.
        assert_eq!(heading((954, 2356), (1280, 720), &screens).aim, (1280, 720));
        assert_eq!(heading((954, 2356), (2269, 338), &screens).aim, (1871, 338));
        assert_eq!(heading((954, 2356), (5, 5), &screens).aim, (48, 5));
        // Two monitors away: for the nearest pixels of the one between.
        assert_eq!(
            heading((-800, 2000), (3000, 2000), &screens).aim,
            (1919, 2000)
        );
        // Without monitors known, or off them all: straight for the point.
        assert_eq!(heading((954, 2356), (2269, 338), &[]).aim, (2269, 338));
        assert_eq!(heading((954, 9000), (2269, 338), &screens).aim, (2269, 338));
    }

    #[test]
    fn a_step_leaves_a_monitor_clear_of_its_corners_only() {
        let screens = Desk::game_pc((0, 0)).screens();
        let (approach, target) = (Approach::default(), (2269, 338));
        let step = |cursor| approach.step(cursor, &heading(cursor, target, &screens));
        // At the gate the step goes on over the seam, on a slant too.
        assert_eq!(step((954, 2356)), (459, -1009));
        assert_eq!(step((1895, 1460)), (-12, -561));
        // Beside the corner it goes as far as the monitor's edge, and along it.
        assert_eq!(step((1900, 1460)), (-15, -20));
        assert_eq!(step((1919, 1440)), (-24, 0));
        // The same toward the monitor to the right, from below its corner.
        let right = |cursor| approach.step(cursor, &heading(cursor, (3000, 2000), &screens));
        assert_eq!(right((1900, 1450)), (19, 275));
        assert_eq!(right((1900, 1500)), (550, 250));
    }

    #[test]
    fn the_cursor_is_fast_far_from_the_point_and_slows_down_toward_it() {
        let (start, target) = ((300, 700), (2300, 700));
        let way = over_the_desk(Approach::default(), start, target);
        let mut before = start.0;
        let lengths: Vec<i32> = way
            .iter()
            .map(|at| at.0 - mem::replace(&mut before, at.0))
            .collect();
        assert!(lengths[0] > 1000, "{lengths:?}");
        assert!(
            lengths.windows(2).all(|pair| pair[0] >= pair[1]),
            "{lengths:?}"
        );
        assert!(lengths.iter().all(|&length| length > 0), "{lengths:?}");
        assert_eq!(lengths.last(), Some(&1));
    }

    #[test]
    fn the_cursor_never_goes_past_the_point_on_a_scaled_monitor() {
        // The drag that went to and fro on 2026-12-02: on a monitor at 125 %, each of
        // its thirty short ways went past its point and came back.
        for length in [1, 2, 3, 12, 47, 300, 1412] {
            let (start, target) = ((527, 700), (527 + length, 700));
            for approach in [Approach::default(), Approach::held()] {
                let way = over_the_desk(approach, start, target);
                assert!(way.iter().all(|at| at.0 <= target.0), "{length}: {way:?}");
            }
        }
    }

    #[test]
    fn a_drag_goes_at_a_hands_speed_and_straight() {
        let screens = Desk::game_pc((0, 0)).screens();
        let (approach, target) = (Approach::held(), (1939, 400));
        let step = |cursor| approach.step(cursor, &heading(cursor, target, &screens));
        // A short move at a time, both axes cut alike so the way stays straight.
        assert_eq!(step((527, 700)), (32, -7));
        assert_eq!(step((1939, 1000)), (0, -32));
        assert_eq!(step((1929, 396)), (5, 2), "the last stretch slows down");
        let way = over_the_desk(approach, (527, 700), target);
        assert_eq!(way.last(), Some(&target));
        assert!(way.len() > 30, "{} moves", way.len());
    }

    #[test]
    fn a_step_past_the_point_halves_what_later_steps_may_take() {
        let straight = |target| heading((0, 0), target, &[]);
        let approach = Approach::default();
        assert_eq!(approach.step((0, 0), &straight((40, -24))), (20, -12));
        assert_eq!(
            approach.step((0, 0), &straight((6000, -30))),
            (1016, -5),
            "no more than eight moves of the board, cut alike along both axes"
        );
        // Eight counts took the cursor past a point two pixels away, along x only.
        let past = approach.after((8, 8), (2, 20), (5, 8));
        assert_eq!(past.step((0, 0), &straight((100, 100))), (4, 50));
        // Short of the point, or pushed along an axis the board did not move: no limit.
        let short = approach.after((8, 0), (20, 0), (5, 3));
        assert_eq!(short.step((0, 0), &straight((0, 100))), (0, 50));
        // The limit only goes down, to the one count that goes no farther than a pixel.
        let slowest = past.after((1, 0), (1, 0), (2, 0));
        assert_eq!(slowest.step((0, 0), &straight((100, 0))).0, 1);
        assert_eq!(slowest.step((0, 0), &straight((-100, 0))).0, -1);
    }

    #[test]
    fn the_boards_answer_is_done_refused_or_unclear() {
        assert_eq!(reply("ok\r\n"), Reply::Done);
        assert_eq!(
            reply("error unknown command\n"),
            Reply::Refused("unknown command".into()),
            "a board with older firmware"
        );
        assert_eq!(reply(""), Reply::Unclear, "nothing came in time");
        assert_eq!(reply("okay"), Reply::Unclear);
    }

    #[test]
    fn a_point_of_the_window_is_a_fraction_of_its_client_area() {
        assert_eq!(in_client((1920, 1080), 0.5, 0.25), (960, 270));
        assert_eq!(in_client((1280, 720), 0.0, 0.0), (0, 0));
        assert_eq!(
            in_client((1921, 1080), 0.5, 1.0),
            (961, 1079),
            "the far edge is the last pixel inside, not the first one outside"
        );
        assert_eq!(in_client((0, 0), 1.0, 1.0), (0, 0), "a window with no area");
    }

    #[test]
    fn a_click_is_a_left_single_click_unless_told() {
        let click: ClickRequest =
            serde_json::from_str(r#"{"process": "a.exe", "x": 0.5, "y": 0.5}"#).unwrap();
        assert_eq!(click.process, "a.exe");
        assert_eq!(click.button, MouseButton::Left);
        assert_eq!(click.count, 1);
        let click: ClickRequest = serde_json::from_str(
            r#"{"process": "a.exe", "x": 0.5, "y": 0.5, "button": "right", "count": 2}"#,
        )
        .unwrap();
        assert_eq!(click.button, MouseButton::Right);
        assert_eq!(click.count, 2);
        assert!(
            serde_json::from_str::<ClickRequest>(
                r#"{"process": "a.exe", "x": 0.5, "y": 0.5, "button": "side"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ClickRequest>(r#"{"x": 0.5, "y": 0.5}"#).is_err(),
            "the request says in which program's window"
        );
        let drag: DragRequest = serde_json::from_str(
            r#"{"process": "a.exe", "x": 0.1, "y": 0.2, "to_x": 0.3, "to_y": 0.4}"#,
        )
        .unwrap();
        assert_eq!(drag.button, MouseButton::Left);
    }

    #[test]
    fn the_board_is_known_by_its_greeting() {
        assert!(is_greeting("windows-link mouse 1\r\n"));
        assert!(is_greeting("windows-link mouse"));
        assert!(!is_greeting("windows-link mousetrap"));
        assert!(!is_greeting("ok"));
        assert!(!is_greeting(""));
    }

    #[test]
    fn only_ports_of_known_boards_are_asked() {
        let ports = vec![
            ("COM3".to_owned(), Some(0x2E8A)),
            ("COM4".to_owned(), Some(0x0403)),
            ("COM5".to_owned(), None),
            ("COM7".to_owned(), Some(0x239A)),
        ];
        assert_eq!(candidate_ports(&ports), ["COM3", "COM7"]);
    }

    fn request(process: &str, x: f64, y: f64, notches: i32) -> WheelRequest {
        WheelRequest {
            process: process.into(),
            x,
            y,
            notches,
        }
    }

    #[test]
    fn the_mouse_works_in_the_window_of_the_program_the_request_names() {
        // Any program: the board is a mouse, and the one who asks says where it works.
        for name in ["BlueArchive.exe", "notepad.exe", " Some Game.exe "] {
            let wheel = plan(request(name, 0.75, 0.55, -3), false).unwrap();
            assert_eq!(wheel.process, name.trim());
            assert_eq!((wheel.x, wheel.y), (0.75, 0.55));
            assert_eq!(wheel.motion, Motion::Wheel { notches: -3 });
        }
        // A file name, as Windows lists running programs: not empty, and no path.
        for bad in ["", "  ", "C:\\Games\\BlueArchive.exe", "bin/game.exe"] {
            assert!(
                matches!(
                    plan(request(bad, 0.5, 0.5, 1), false),
                    Err(PlanError::Invalid(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_wheel_needs_sane_values_and_the_user_away() {
        assert_eq!(
            plan(request("BlueArchive.exe", 0.5, 0.5, 1), true),
            Err(PlanError::Held)
        );
        for bad in [
            request("BlueArchive.exe", 1.5, 0.5, 1),
            request("BlueArchive.exe", 0.5, -0.1, 1),
            request("BlueArchive.exe", 0.5, 0.5, 0),
            request("BlueArchive.exe", 0.5, 0.5, 21),
            request("BlueArchive.exe", 0.5, 0.5, -21),
        ] {
            assert!(matches!(plan(bad, false), Err(PlanError::Invalid(_))));
        }
    }

    fn click(x: f64, y: f64, count: u8) -> ClickRequest {
        ClickRequest {
            process: "BlueArchive.exe".into(),
            x,
            y,
            button: MouseButton::Right,
            count,
        }
    }

    #[test]
    fn a_click_needs_a_point_in_the_window_and_one_or_two_presses() {
        let planned = plan(click(0.25, 1.0, 2), false).unwrap();
        assert_eq!(planned.process, "BlueArchive.exe");
        assert_eq!((planned.x, planned.y), (0.25, 1.0));
        assert_eq!(
            planned.motion,
            Motion::Click {
                button: MouseButton::Right,
                count: 2
            }
        );
        assert_eq!(plan(click(0.5, 0.5, 1), true), Err(PlanError::Held));
        for bad in [click(0.5, 1.01, 1), click(0.5, 0.5, 0), click(0.5, 0.5, 3)] {
            assert!(matches!(plan(bad, false), Err(PlanError::Invalid(_))));
        }
    }

    fn drag(to_x: f64, to_y: f64) -> DragRequest {
        DragRequest {
            process: "BlueArchive.exe".into(),
            x: 0.5,
            y: 0.8,
            to_x,
            to_y,
            button: MouseButton::Left,
        }
    }

    #[test]
    fn a_drag_starts_and_ends_inside_the_window() {
        let planned = plan(drag(0.5, 0.2), false).unwrap();
        assert_eq!((planned.x, planned.y), (0.5, 0.8));
        assert_eq!(
            planned.motion,
            Motion::Drag {
                to_x: 0.5,
                to_y: 0.2,
                button: MouseButton::Left
            }
        );
        assert_eq!(plan(drag(0.5, 0.2), true), Err(PlanError::Held));
        for bad in [drag(1.2, 0.2), drag(0.5, -0.5)] {
            assert!(matches!(plan(bad, false), Err(PlanError::Invalid(_))));
        }
    }
}
