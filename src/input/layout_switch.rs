// SPDX-License-Identifier: GPL-3.0-only

//! WMDE: the layout switch bound to a pair of modifiers (Alt+Shift, Ctrl+Shift, Ctrl+Alt).
//!
//! As xkeyboard-config writes these `grp:` options, the second modifier of the pair turns
//! into `ISO_Next_Group` while the first is held: the layout changes as that key goes down,
//! and the key no longer acts as its modifier, so Ctrl+Shift+C arrives as Ctrl+C and
//! Alt+Shift+Tab as Alt+Tab. Here the options are kept out of the keymap that xkbcommon and
//! the clients compile, and the compositor switches the layout itself, as Windows does: when
//! a key of the pair is released, and only if no other key went down after the pair was
//! pressed.

/// xkb keycodes (evdev + 8) of the modifiers the pairs are made of.
const LEFT_CTRL: u32 = 29 + 8;
const LEFT_SHIFT: u32 = 42 + 8;
const RIGHT_SHIFT: u32 = 54 + 8;
const LEFT_ALT: u32 = 56 + 8;
const RIGHT_CTRL: u32 = 97 + 8;
const RIGHT_ALT: u32 = 100 + 8;

/// Two keys that switch the layout together, and whether to the next layout or the previous.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pair {
    keys: [u32; 2],
    forward: bool,
}

const fn pair(a: u32, b: u32, forward: bool) -> Pair {
    Pair {
        keys: [a, b],
        forward,
    }
}

/// The pairs of a `grp:` option (without the prefix), as `symbols/group` defines them; `None`
/// for an option that is not a pair of modifiers.
fn option_pairs(option: &str) -> Option<&'static [Pair]> {
    const LCTRL_LSHIFT: Pair = pair(LEFT_CTRL, LEFT_SHIFT, true);
    const RCTRL_RSHIFT: Pair = pair(RIGHT_CTRL, RIGHT_SHIFT, true);
    const LCTRL_LALT: Pair = pair(LEFT_CTRL, LEFT_ALT, true);
    const RCTRL_RALT: Pair = pair(RIGHT_CTRL, RIGHT_ALT, true);
    const LALT_LSHIFT: Pair = pair(LEFT_ALT, LEFT_SHIFT, true);
    const RALT_RSHIFT: Pair = pair(RIGHT_ALT, RIGHT_SHIFT, true);
    // `_bidir`: the left pair goes back.
    const LCTRL_LSHIFT_BACK: Pair = pair(LEFT_CTRL, LEFT_SHIFT, false);
    const LCTRL_LALT_BACK: Pair = pair(LEFT_CTRL, LEFT_ALT, false);
    const LALT_LSHIFT_BACK: Pair = pair(LEFT_ALT, LEFT_SHIFT, false);
    Some(match option {
        "ctrl_shift_toggle" => &[LCTRL_LSHIFT, RCTRL_RSHIFT],
        "lctrl_lshift_toggle" => &[LCTRL_LSHIFT],
        "rctrl_rshift_toggle" => &[RCTRL_RSHIFT],
        "ctrl_shift_toggle_bidir" => &[LCTRL_LSHIFT_BACK, RCTRL_RSHIFT],
        "ctrl_alt_toggle" => &[LCTRL_LALT, RCTRL_RALT],
        "lctrl_lalt_toggle" => &[LCTRL_LALT],
        "rctrl_ralt_toggle" => &[RCTRL_RALT],
        "ctrl_alt_toggle_bidir" => &[LCTRL_LALT_BACK, RCTRL_RALT],
        "alt_shift_toggle" => &[LALT_LSHIFT, RALT_RSHIFT],
        "lalt_lshift_toggle" => &[LALT_LSHIFT],
        "ralt_rshift_toggle" => &[RALT_RSHIFT],
        "alt_shift_toggle_bidir" => &[LALT_LSHIFT_BACK, RALT_RSHIFT],
        _ => return None,
    })
}

/// The pairs of all the pair options in a comma separated `options` string.
pub fn pairs(options: Option<&str>) -> Vec<Pair> {
    options
        .into_iter()
        .flat_map(|options| options.split(','))
        .filter_map(|option| option.trim().strip_prefix("grp:"))
        .filter_map(option_pairs)
        .flatten()
        .copied()
        .collect()
}

/// `options` without the pair options, for the keymap; `None` when nothing is left.
pub fn keymap_options(options: Option<&str>) -> Option<String> {
    let kept = options?
        .split(',')
        .map(str::trim)
        .filter(|option| {
            !option.is_empty()
                && option
                    .strip_prefix("grp:")
                    .is_none_or(|grp| option_pairs(grp).is_none())
        })
        .collect::<Vec<_>>();
    (!kept.is_empty()).then(|| kept.join(","))
}

/// Which keys of the pairs are down, and whether the press still counts as a layout switch.
#[derive(Debug, Default)]
pub struct Tracker {
    held: Vec<u32>,
    /// A key went down that makes this a shortcut rather than a switch; cleared once no key of
    /// the pairs is held.
    spoiled: bool,
    /// The pair down on its own, waiting for a release.
    armed: Option<Pair>,
}

impl Tracker {
    /// Takes a key event (xkb keycode). Returns the direction to switch the layout in, on the
    /// release that ends a pair pressed with nothing else.
    pub fn key(&mut self, pairs: &[Pair], code: u32, pressed: bool) -> Option<bool> {
        let of_a_pair = pairs.iter().any(|p| p.keys.contains(&code));
        if pressed {
            if self.held.contains(&code) {
                return None;
            }
            if self.armed.take().is_some() || (!of_a_pair && !self.held.is_empty()) {
                self.spoiled = true;
            }
            if of_a_pair {
                self.held.push(code);
                if !self.spoiled && self.held.len() == 2 {
                    self.armed = pairs
                        .iter()
                        .find(|p| p.keys.iter().all(|k| self.held.contains(k)))
                        .copied();
                }
            }
            None
        } else {
            let fired = self
                .armed
                .take()
                .filter(|p| p.keys.contains(&code))
                .map(|p| p.forward);
            if fired.is_some() {
                self.spoiled = true;
            }
            self.held.retain(|&k| k != code);
            if self.held.is_empty() {
                self.spoiled = false;
            }
            fired
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAB: u32 = 15 + 8;
    const T: u32 = 20 + 8;

    fn feed(options: &str, events: &[(u32, bool)]) -> Vec<bool> {
        let pairs = pairs(Some(options));
        let mut tracker = Tracker::default();
        events
            .iter()
            .filter_map(|&(code, pressed)| tracker.key(&pairs, code, pressed))
            .collect()
    }

    #[test]
    fn keymap_keeps_every_option_but_the_pairs() {
        assert_eq!(
            keymap_options(Some("grp:alt_shift_toggle,compose:ralt, grp:caps_toggle")),
            Some("compose:ralt,grp:caps_toggle".to_string())
        );
        assert_eq!(keymap_options(Some("grp:ctrl_shift_toggle")), None);
        assert_eq!(keymap_options(Some("")), None);
        assert_eq!(keymap_options(None), None);
    }

    #[test]
    fn options_give_their_pairs() {
        assert_eq!(pairs(Some("grp:alt_shift_toggle")).len(), 2);
        assert_eq!(pairs(Some("grp:lctrl_lshift_toggle,compose:ralt")).len(), 1);
        assert!(pairs(Some("grp:caps_toggle")).is_empty());
        let bidir = pairs(Some("grp:alt_shift_toggle_bidir"));
        assert_eq!(bidir.iter().filter(|p| !p.forward).count(), 1);
    }

    #[test]
    fn the_pair_alone_switches_on_release_either_order() {
        let opts = "grp:alt_shift_toggle";
        let alt_first = [
            (LEFT_ALT, true),
            (LEFT_SHIFT, true),
            (LEFT_SHIFT, false),
            (LEFT_ALT, false),
        ];
        assert_eq!(feed(opts, &alt_first), vec![true]);
        let shift_first = [
            (LEFT_SHIFT, true),
            (LEFT_ALT, true),
            (LEFT_ALT, false),
            (LEFT_SHIFT, false),
        ];
        assert_eq!(feed(opts, &shift_first), vec![true]);
    }

    #[test]
    fn another_key_in_between_makes_it_a_shortcut() {
        let alt_shift_tab = [
            (LEFT_ALT, true),
            (LEFT_SHIFT, true),
            (TAB, true),
            (TAB, false),
            (LEFT_SHIFT, false),
            (LEFT_ALT, false),
        ];
        assert!(feed("grp:alt_shift_toggle", &alt_shift_tab).is_empty());
        let ctrl_shift_t = [
            (LEFT_CTRL, true),
            (LEFT_SHIFT, true),
            (T, true),
            (T, false),
            (LEFT_CTRL, false),
            (LEFT_SHIFT, false),
        ];
        assert!(feed("grp:ctrl_shift_toggle", &ctrl_shift_t).is_empty());
    }

    #[test]
    fn a_key_held_from_before_or_a_third_modifier_spoils_it() {
        let ctrl_alt_shift = [
            (LEFT_CTRL, true),
            (LEFT_SHIFT, true),
            (LEFT_ALT, true),
            (LEFT_ALT, false),
            (LEFT_SHIFT, false),
            (LEFT_CTRL, false),
        ];
        assert!(
            feed(
                "grp:ctrl_shift_toggle,grp:alt_shift_toggle",
                &ctrl_alt_shift
            )
            .is_empty()
        );
        let shift_then_tab_then_alt = [
            (LEFT_SHIFT, true),
            (TAB, true),
            (LEFT_ALT, true),
            (LEFT_ALT, false),
            (TAB, false),
            (LEFT_SHIFT, false),
        ];
        assert!(feed("grp:alt_shift_toggle", &shift_then_tab_then_alt).is_empty());
    }

    #[test]
    fn one_switch_per_press_and_the_next_press_counts_again() {
        let twice = [
            (LEFT_ALT, true),
            (LEFT_SHIFT, true),
            (LEFT_SHIFT, false),
            (LEFT_ALT, false),
            (LEFT_ALT, true),
            (LEFT_SHIFT, true),
            (LEFT_ALT, false),
            (LEFT_SHIFT, false),
        ];
        assert_eq!(feed("grp:alt_shift_toggle", &twice), vec![true, true]);
        let after_shortcut = [
            (LEFT_ALT, true),
            (LEFT_SHIFT, true),
            (TAB, true),
            (TAB, false),
            (LEFT_SHIFT, false),
            (LEFT_ALT, false),
            (LEFT_ALT, true),
            (LEFT_SHIFT, true),
            (LEFT_SHIFT, false),
            (LEFT_ALT, false),
        ];
        assert_eq!(feed("grp:alt_shift_toggle", &after_shortcut), vec![true]);
    }

    #[test]
    fn mixed_sides_are_no_pair_and_bidir_goes_back_on_the_left() {
        let left_alt_right_shift = [
            (LEFT_ALT, true),
            (RIGHT_SHIFT, true),
            (RIGHT_SHIFT, false),
            (LEFT_ALT, false),
        ];
        assert!(feed("grp:alt_shift_toggle", &left_alt_right_shift).is_empty());
        let left = [
            (LEFT_CTRL, true),
            (LEFT_SHIFT, true),
            (LEFT_SHIFT, false),
            (LEFT_CTRL, false),
        ];
        assert_eq!(feed("grp:ctrl_shift_toggle_bidir", &left), vec![false]);
        let right = [
            (RIGHT_CTRL, true),
            (RIGHT_SHIFT, true),
            (RIGHT_CTRL, false),
            (RIGHT_SHIFT, false),
        ];
        assert_eq!(feed("grp:ctrl_shift_toggle_bidir", &right), vec![true]);
    }
}
