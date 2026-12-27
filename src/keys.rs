use crate::scroll::Mode;
use evdev::{AttributeSet, AttributeSetRef, EventType, InputEvent, KeyCode};
use std::collections::{BTreeMap, HashMap};

/// What a key of `[keys]` is bound to. `config` reads and writes it as TOML.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Binding {
    /// Another key, which is pressed and released as this one is.
    Key(KeyCode),
    /// The mode is in force while the key is down, and the key itself sends nothing. Let
    /// go within `tap_ms` and before the motion makes a notch, it presses and releases
    /// `tap`.
    Hold {
        mode: Mode,
        tap: Option<KeyCode>,
        tap_ms: u32,
    },
    /// Each press enters the mode, or leaves it.
    Toggle(Mode),
}

impl Binding {
    pub const TAP_MS: u32 = 200;

    /// The key that it sends, which the clone must have.
    pub fn output(&self) -> Option<KeyCode> {
        match self {
            Binding::Key(key) => Some(*key),
            Binding::Hold { tap, .. } => *tap,
            Binding::Toggle(_) => None,
        }
    }

    pub fn mode(&self) -> Option<Mode> {
        match self {
            Binding::Key(_) => None,
            Binding::Hold { mode, .. } | Binding::Toggle(mode) => Some(*mode),
        }
    }
}

/// `[keys]`, by the key that is bound.
pub type Bindings = BTreeMap<KeyCode, Binding>;

/// A key that is down and bound to `Binding::Hold`.
#[derive(Debug)]
struct Hold {
    key: KeyCode,
    mode: Mode,
    since_us: u64,
    /// The path of the motion since the press, in notches.
    travelled: f64,
}

/// What becomes of the keys on their way to the clone, and which mode they put in force.
/// It is given each key event with its time, and not the device that sent it.
#[derive(Default)]
pub struct Keys {
    bindings: Bindings,
    /// The keys of the device that are down, as far as their events told.
    down: AttributeSet<KeyCode>,
    /// How many keys that are down hold each key of the clone down: two may send the
    /// same one, which is released with the last of them.
    holders: HashMap<KeyCode, u32>,
    /// In the order they were pressed: the mode of the last is in force.
    holds: Vec<Hold>,
    toggled: Option<Mode>,
    entered: bool,
    /// The taps that are pressed and wait for their release.
    tapped: Vec<KeyCode>,
}

fn key_event(key: KeyCode, value: i32) -> InputEvent {
    InputEvent::new(EventType::KEY.0, key.0, value)
}

impl Keys {
    pub fn new(bindings: Bindings) -> Keys {
        Keys {
            bindings,
            ..Keys::default()
        }
    }

    /// The mode that takes the motion, if one does. A held key comes before a toggled
    /// mode, which is back when the key is let go.
    pub fn mode(&self) -> Option<Mode> {
        self.holds.last().map(|hold| hold.mode).or(self.toggled)
    }

    /// Whether a key changed the mode since this was last asked. A mode that is entered
    /// starts with nothing left of the motion before.
    pub fn entered(&mut self) -> bool {
        std::mem::take(&mut self.entered)
    }

    /// Counts motion that a mode took, in notches, against the taps of the held keys.
    pub fn moved(&mut self, notches: f64) {
        for hold in &mut self.holds {
            hold.travelled += notches;
        }
    }

    /// Takes one key event of the device, at `t_us`, and adds what the clone gets for it.
    pub fn key(&mut self, key: KeyCode, value: i32, t_us: u64, out: &mut Vec<InputEvent>) {
        self.event(key, value, t_us, true, out);
    }

    /// Takes the keys that the device holds down when events were lost, and adds what
    /// the clone gets for those that changed unseen.
    pub fn sync(&mut self, now: &AttributeSetRef<KeyCode>, t_us: u64, out: &mut Vec<InputEvent>) {
        let differs = |key: &KeyCode| now.contains(*key) != self.down.contains(*key);
        let either = self.down.iter().chain(now.iter());
        let changed: Vec<KeyCode> = either.filter(differs).collect();
        for key in changed {
            self.event(key, now.contains(key) as i32, t_us, false, out);
        }
    }

    /// Adds the releases of the taps. They go in a frame of their own, after the one with
    /// the presses: a press and a release in one frame may be read as no press.
    pub fn release_taps(&mut self, out: &mut Vec<InputEvent>) {
        for tap in std::mem::take(&mut self.tapped) {
            self.release(tap, out);
        }
    }

    /// `seen` is false when only the key's state tells of the event. Whether the key
    /// moved in between, or when it was let go, is then unknown, so it makes no tap.
    fn event(
        &mut self,
        key: KeyCode,
        value: i32,
        t_us: u64,
        seen: bool,
        out: &mut Vec<InputEvent>,
    ) {
        // A press of a key that is down changes nothing, and neither does a release or a
        // repeat of one whose press was never seen, as of one held since before the start.
        if self.down.contains(key) == (value == 1) {
            return;
        }
        match value {
            0 => self.down.remove(key),
            1 => self.down.insert(key),
            _ => {}
        }
        let to = match self.bindings.get(&key).copied() {
            None => key,
            Some(Binding::Key(to)) => to,
            Some(Binding::Hold { mode, tap, tap_ms }) => {
                if value == 1 {
                    self.holds.push(Hold {
                        key,
                        mode,
                        since_us: t_us,
                        travelled: 0.0,
                    });
                    self.entered = true;
                } else if value == 0
                    && let Some(i) = self.holds.iter().position(|hold| hold.key == key)
                {
                    let hold = self.holds.remove(i);
                    self.entered = true;
                    let quick = t_us.saturating_sub(hold.since_us) <= u64::from(tap_ms) * 1000;
                    if let Some(tap) = tap.filter(|_| seen && quick && hold.travelled < 1.0) {
                        self.press(tap, out);
                        self.tapped.push(tap);
                    }
                }
                return;
            }
            Some(Binding::Toggle(mode)) => {
                // Not on a repeat, which would leave the mode again.
                if value == 1 {
                    self.toggled = Some(mode).filter(|_| self.toggled != Some(mode));
                    self.entered = true;
                }
                return;
            }
        };
        match value {
            0 => self.release(to, out),
            1 => self.press(to, out),
            _ => out.push(key_event(to, value)),
        }
    }

    fn press(&mut self, key: KeyCode, out: &mut Vec<InputEvent>) {
        let holders = self.holders.entry(key).or_insert(0);
        *holders += 1;
        if *holders == 1 {
            out.push(key_event(key, 1));
        }
    }

    fn release(&mut self, key: KeyCode, out: &mut Vec<InputEvent>) {
        let Some(holders) = self.holders.get_mut(&key) else {
            return;
        };
        *holders -= 1;
        if *holders == 0 {
            self.holders.remove(&key);
            out.push(key_event(key, 0));
        }
    }
}

#[cfg(test)]
mod tests {
    // written without being run, 2026-12-27; remove this line once it has passed
    use super::*;

    const LEFT: KeyCode = KeyCode::BTN_LEFT;
    const MIDDLE: KeyCode = KeyCode::BTN_MIDDLE;
    const SIDE: KeyCode = KeyCode::BTN_SIDE;
    const EXTRA: KeyCode = KeyCode::BTN_EXTRA;
    const TASK: KeyCode = KeyCode::BTN_TASK;
    const HOME: KeyCode = KeyCode::KEY_HOME;

    /// SIDE sends HOME, EXTRA scrolls while it is held and taps MIDDLE, TASK toggles.
    fn keys() -> Keys {
        let hold = Binding::Hold {
            mode: Mode::ScrollY,
            tap: Some(MIDDLE),
            tap_ms: Binding::TAP_MS,
        };
        Keys::new(Bindings::from([
            (SIDE, Binding::Key(HOME)),
            (EXTRA, hold),
            (TASK, Binding::Toggle(Mode::Scroll)),
        ]))
    }

    fn plain(events: Vec<InputEvent>) -> Vec<(KeyCode, i32)> {
        let one = |ev: &InputEvent| {
            assert_eq!(ev.event_type(), EventType::KEY);
            (KeyCode(ev.code()), ev.value())
        };
        events.iter().map(one).collect()
    }

    /// What the clone gets for one key event at `t_ms`.
    fn key(k: &mut Keys, key: KeyCode, value: i32, t_ms: u64) -> Vec<(KeyCode, i32)> {
        let mut out = Vec::new();
        k.key(key, value, t_ms * 1000, &mut out);
        plain(out)
    }

    /// What the clone gets when events were lost and the device holds `held` down.
    fn sync(k: &mut Keys, held: &[KeyCode], t_ms: u64) -> Vec<(KeyCode, i32)> {
        let mut out = Vec::new();
        let held: AttributeSet<KeyCode> = held.iter().collect();
        k.sync(&held, t_ms * 1000, &mut out);
        plain(out)
    }

    fn released_taps(k: &mut Keys) -> Vec<(KeyCode, i32)> {
        let mut out = Vec::new();
        k.release_taps(&mut out);
        plain(out)
    }

    #[test]
    fn a_key_bound_to_a_key_follows_it_and_the_others_pass() {
        let k = &mut keys();
        assert_eq!(key(k, SIDE, 1, 0), [(HOME, 1)]);
        assert_eq!(key(k, SIDE, 2, 300), [(HOME, 2)]);
        assert_eq!(key(k, LEFT, 1, 310), [(LEFT, 1)]);
        assert_eq!(key(k, SIDE, 0, 320), [(HOME, 0)]);
        assert_eq!(key(k, LEFT, 0, 330), [(LEFT, 0)]);
        assert_eq!(k.mode(), None);
    }

    #[test]
    fn a_key_whose_press_was_not_seen_sends_nothing() {
        let k = &mut keys();
        for held_before in [SIDE, LEFT, EXTRA] {
            assert!(key(k, held_before, 2, 0).is_empty());
            assert!(key(k, held_before, 0, 10).is_empty());
        }
        assert!(released_taps(k).is_empty());
        // A second press without a release is not a second holder.
        assert_eq!(key(k, LEFT, 1, 20), [(LEFT, 1)]);
        assert!(key(k, LEFT, 1, 30).is_empty());
        assert_eq!(key(k, LEFT, 0, 40), [(LEFT, 0)]);
    }

    #[test]
    fn a_key_that_two_send_is_released_with_the_last_of_them() {
        let k = &mut Keys::new(Bindings::from([(SIDE, Binding::Key(MIDDLE))]));
        assert_eq!(key(k, SIDE, 1, 0), [(MIDDLE, 1)]);
        assert!(key(k, MIDDLE, 1, 10).is_empty());
        assert!(key(k, SIDE, 0, 20).is_empty());
        assert_eq!(key(k, MIDDLE, 0, 30), [(MIDDLE, 0)]);
        // A tap of a key that is down is not seen, and does not release it.
        let k = &mut keys();
        assert_eq!(key(k, MIDDLE, 1, 0), [(MIDDLE, 1)]);
        assert!(key(k, EXTRA, 1, 10).is_empty());
        assert!(key(k, EXTRA, 0, 20).is_empty());
        assert!(released_taps(k).is_empty());
        assert_eq!(key(k, MIDDLE, 0, 30), [(MIDDLE, 0)]);
    }

    #[test]
    fn a_held_key_sends_nothing_and_its_mode_is_in_force_until_it_is_let_go() {
        let k = &mut keys();
        assert!(!k.entered());
        assert!(key(k, EXTRA, 1, 0).is_empty());
        assert_eq!(k.mode(), Some(Mode::ScrollY));
        assert!(k.entered() && !k.entered());
        assert!(key(k, EXTRA, 2, 250).is_empty());
        assert!(key(k, EXTRA, 0, 500).is_empty());
        assert_eq!(k.mode(), None);
        assert!(released_taps(k).is_empty());
    }

    #[test]
    fn a_key_let_go_soon_and_without_a_notch_of_motion_taps() {
        let k = &mut keys();
        key(k, EXTRA, 1, 1000);
        k.moved(0.5);
        k.moved(0.25);
        assert_eq!(key(k, EXTRA, 0, 1200), [(MIDDLE, 1)]);
        // The release is for the next frame, and comes once.
        assert_eq!(released_taps(k), [(MIDDLE, 0)]);
        assert!(released_taps(k).is_empty());
        // Too late.
        key(k, EXTRA, 1, 2000);
        assert!(key(k, EXTRA, 0, 2201).is_empty());
        // Too far: the path counts, and not where it ended.
        key(k, EXTRA, 1, 3000);
        k.moved(0.5);
        k.moved(0.5);
        assert!(key(k, EXTRA, 0, 3010).is_empty());
        assert!(released_taps(k).is_empty());
        // The motion of the press before does not count.
        key(k, EXTRA, 1, 4000);
        assert_eq!(key(k, EXTRA, 0, 4010), [(MIDDLE, 1)]);
        assert_eq!(released_taps(k), [(MIDDLE, 0)]);
    }

    #[test]
    fn each_press_of_a_toggle_enters_or_leaves_and_a_repeat_does_neither() {
        let k = &mut keys();
        assert!(key(k, TASK, 1, 0).is_empty());
        assert!(k.entered());
        for (value, t_ms) in [(2, 250), (2, 280), (0, 300)] {
            assert!(key(k, TASK, value, t_ms).is_empty());
            assert_eq!(k.mode(), Some(Mode::Scroll));
        }
        assert!(!k.entered());
        assert!(key(k, TASK, 1, 400).is_empty());
        assert_eq!(k.mode(), None);
        assert!(key(k, TASK, 0, 500).is_empty());
        assert_eq!(k.mode(), None);
    }

    #[test]
    fn a_toggle_of_another_mode_changes_to_its_mode() {
        let k = &mut Keys::new(Bindings::from([
            (SIDE, Binding::Toggle(Mode::Scroll)),
            (EXTRA, Binding::Toggle(Mode::ScrollX)),
        ]));
        for (toggle, mode) in [(SIDE, Mode::Scroll), (EXTRA, Mode::ScrollX)] {
            key(k, toggle, 1, 0);
            key(k, toggle, 0, 10);
            assert_eq!(k.mode(), Some(mode));
        }
        key(k, EXTRA, 1, 20);
        assert_eq!(k.mode(), None);
    }

    #[test]
    fn a_held_key_takes_over_from_a_toggled_mode_and_gives_it_back() {
        let k = &mut keys();
        key(k, TASK, 1, 0);
        key(k, TASK, 0, 10);
        assert!(k.entered());
        key(k, EXTRA, 1, 1000);
        assert_eq!((k.mode(), k.entered()), (Some(Mode::ScrollY), true));
        k.moved(2.0);
        assert!(key(k, EXTRA, 0, 1010).is_empty());
        assert_eq!((k.mode(), k.entered()), (Some(Mode::Scroll), true));
        // Leaving the toggled mode under a held key shows when the key is let go.
        key(k, EXTRA, 1, 2000);
        key(k, TASK, 1, 2010);
        assert_eq!(k.mode(), Some(Mode::ScrollY));
        key(k, EXTRA, 0, 2500);
        assert_eq!(k.mode(), None);
    }

    #[test]
    fn after_lost_events_the_keys_that_changed_go_through_the_bindings() {
        let k = &mut keys();
        assert_eq!(sync(k, &[LEFT, SIDE], 0), [(LEFT, 1), (HOME, 1)]);
        assert!(sync(k, &[LEFT, SIDE], 10).is_empty());
        assert_eq!(key(k, SIDE, 0, 20), [(HOME, 0)]);
        assert_eq!(key(k, SIDE, 1, 30), [(HOME, 1)]);
        assert_eq!(sync(k, &[], 40), [(LEFT, 0), (HOME, 0)]);
        // The press of a toggle was lost with the others.
        assert!(sync(k, &[TASK], 50).is_empty());
        assert_eq!(k.mode(), Some(Mode::Scroll));
    }

    #[test]
    fn a_lost_release_of_a_held_key_leaves_the_mode_without_a_tap() {
        let k = &mut keys();
        key(k, EXTRA, 1, 1000);
        assert!(sync(k, &[], 1010).is_empty());
        assert_eq!(k.mode(), None);
        assert!(released_taps(k).is_empty());
        // The release that is then read is of a key that is not down.
        assert!(key(k, EXTRA, 0, 1020).is_empty());
    }

    #[test]
    fn a_lost_press_of_a_held_key_starts_the_hold_from_there() {
        let k = &mut keys();
        assert!(sync(k, &[EXTRA], 1000).is_empty());
        assert_eq!((k.mode(), k.entered()), (Some(Mode::ScrollY), true));
        assert_eq!(key(k, EXTRA, 0, 1100), [(MIDDLE, 1)]);
        assert_eq!(released_taps(k), [(MIDDLE, 0)]);
        assert!(sync(k, &[EXTRA], 2000).is_empty());
        assert!(key(k, EXTRA, 0, 2201).is_empty());
    }
}
