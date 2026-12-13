use opencue_core::config::NexusMode;

// Raw horizontal units from the NEXUS touch reports.
const TAP_SLOP: u16 = 18;
const SWIPE_DISTANCE: i32 = 70;

const BUILT_IN_MODES: [NexusMode; 5] =
    [NexusMode::Sysinfo, NexusMode::Clock, NexusMode::Media, NexusMode::Gaming, NexusMode::Call];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swipe {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Tap(u16),
    Swipe(Swipe),
}

pub struct Contact {
    start: u16,
    last: u16,
    tap: bool,
}

impl Contact {
    pub fn new(x: u16) -> Self {
        Self { start: x, last: x, tap: true }
    }

    pub fn move_to(&mut self, x: u16) -> bool {
        self.last = x;
        self.tap &= self.start.abs_diff(x) <= TAP_SLOP;
        self.tap
    }

    pub fn finish(self) -> Option<Gesture> {
        // The release report may reset X to zero. Use the last position while pressed.
        let distance = i32::from(self.last) - i32::from(self.start);
        if distance <= -SWIPE_DISTANCE {
            Some(Gesture::Swipe(Swipe::Left))
        } else if distance >= SWIPE_DISTANCE {
            Some(Gesture::Swipe(Swipe::Right))
        } else {
            self.tap.then_some(Gesture::Tap(self.start))
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub mode: NexusMode,
    pub page: usize,
}

impl Screen {
    pub fn swipe(&mut self, pages: usize, direction: Swipe) {
        let built_in = BUILT_IN_MODES.iter().position(|&mode| mode == self.mode);
        let current = built_in.map_or(self.page, |index| pages + index);
        let total = pages + BUILT_IN_MODES.len();
        let next = match direction {
            Swipe::Left => (current + 1) % total,
            Swipe::Right => (current + total - 1) % total,
        };
        if next < pages {
            self.mode = NexusMode::Buttons;
            self.page = next;
        } else {
            self.mode = BUILT_IN_MODES[next - pages];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_survive_small_motion_and_swipes_have_a_direction() {
        for (start, end, expected) in [
            (300, 290, Gesture::Tap(300)),
            (300, 200, Gesture::Swipe(Swipe::Left)),
            (200, 300, Gesture::Swipe(Swipe::Right)),
        ] {
            let mut contact = Contact::new(start);
            contact.move_to(end);
            assert_eq!(contact.finish(), Some(expected));
        }
    }

    #[test]
    fn a_short_or_reversed_drag_does_not_tap() {
        let mut contact = Contact::new(200);
        contact.move_to(240);
        assert_eq!(contact.finish(), None);

        let mut contact = Contact::new(200);
        contact.move_to(300);
        contact.move_to(201);
        assert_eq!(contact.finish(), None);
    }

    #[test]
    fn swipes_wrap_through_button_pages_and_built_in_screens_in_both_directions() {
        let mut screen = Screen::default();
        for (mode, page) in [
            (NexusMode::Buttons, 1),
            (NexusMode::Sysinfo, 1),
            (NexusMode::Clock, 1),
            (NexusMode::Media, 1),
            (NexusMode::Gaming, 1),
            (NexusMode::Call, 1),
            (NexusMode::Buttons, 0),
        ] {
            screen.swipe(2, Swipe::Left);
            assert_eq!(screen, Screen { mode, page });
        }
        for mode in BUILT_IN_MODES.into_iter().rev() {
            screen.swipe(2, Swipe::Right);
            assert_eq!(screen.mode, mode);
        }
        screen.swipe(2, Swipe::Right);
        assert_eq!(screen, Screen { mode: NexusMode::Buttons, page: 1 });
        screen.swipe(2, Swipe::Right);
        assert_eq!(screen, Screen::default());
    }
}
