use anyhow::{Context, Result};
use opencue_core::config::{NexusConfig, NexusMode, NexusScreen};

// Raw horizontal units from the NEXUS touch reports.
const TAP_SLOP: u16 = 18;
const SWIPE_DISTANCE: i32 = 70;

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
    pub button_screen: usize,
    pub page: usize,
}

impl Screen {
    pub fn current(self) -> NexusScreen {
        NexusScreen::from_mode(self.mode, self.button_screen)
    }

    pub fn select(&mut self, screen: NexusScreen) {
        self.mode = screen.mode();
        if let NexusScreen::Custom(index) = screen {
            self.button_screen = index;
        }
        self.page = 0;
    }

    pub fn reconcile(&mut self, config: &NexusConfig) {
        if !config.is_visible(self.current())
            && let Some(screen) = config.visible_screens().next()
        {
            self.select(screen);
        }
        if let NexusScreen::Custom(index) = self.current() {
            self.page = self.page.min(config.button_screens[index].pages.len() - 1);
        }
    }

    pub fn change_page(&mut self, config: &NexusConfig, which: &str) -> Result<()> {
        let NexusScreen::Custom(index) = self.current() else { return Ok(()) };
        self.page = config.button_screens[index]
            .page_target(self.page, which)
            .context("page must be next, prev or a number")?;
        Ok(())
    }

    pub fn swipe(&mut self, config: &NexusConfig, direction: Swipe) {
        let screens: Vec<_> = config.visible_screens().collect();
        let Some(current) = screens.iter().position(|&screen| screen == self.current()) else { return };
        let total = screens.len();
        if total == 1 {
            return;
        }
        let next = match direction {
            Swipe::Left => (current + 1) % total,
            Swipe::Right => (current + total - 1) % total,
        };
        self.select(screens[next]);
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
        let config = NexusConfig::default();
        let mut screen = Screen::default();
        for mode in NexusMode::BUILT_IN_SCREENS.into_iter().chain([NexusMode::Buttons]) {
            screen.swipe(&config, Swipe::Left);
            assert_eq!(screen, Screen { mode, ..Default::default() });
        }
        for mode in NexusMode::BUILT_IN_SCREENS.into_iter().rev() {
            screen.swipe(&config, Swipe::Right);
            assert_eq!(screen.mode, mode);
        }
        screen.swipe(&config, Swipe::Right);
        assert_eq!(screen, Screen::default());
    }

    #[test]
    fn page_buttons_stay_inside_the_screen_and_swipes_skip_its_other_pages() {
        let mut config = NexusConfig::default();
        config.button_screens.push(config.button_screens[0].clone());
        let mut screen = Screen::default();
        screen.change_page(&config, "next").unwrap();
        assert_eq!(screen.current(), NexusScreen::Custom(0));
        assert_eq!(screen.page, 1);
        screen.change_page(&config, "next").unwrap();
        assert_eq!(screen.page, 0);
        screen.change_page(&config, "prev").unwrap();
        assert_eq!(screen.page, 1);
        screen.swipe(&config, Swipe::Left);
        assert_eq!(screen.current(), NexusScreen::Custom(1));
        assert_eq!(screen.page, 0);
    }

    #[test]
    fn navigation_skips_hidden_screens_and_recovers_if_the_current_screen_is_hidden() {
        let mut config = NexusConfig::default();
        config.button_screens.push(config.button_screens[0].clone());
        config.set_visible(NexusScreen::Custom(1), false);
        config.set_visible(NexusScreen::BuiltIn(NexusMode::Clock), false);
        let mut screen = Screen::default();
        screen.swipe(&config, Swipe::Left);
        assert_eq!(screen.mode, NexusMode::Sysinfo);
        screen.swipe(&config, Swipe::Left);
        assert_eq!(screen.mode, NexusMode::Media);
        screen.swipe(&config, Swipe::Right);
        assert_eq!(screen.mode, NexusMode::Sysinfo);
        config.set_visible(screen.current(), false);
        screen.reconcile(&config);
        assert_eq!(screen, Screen::default());
    }

    #[test]
    fn one_visible_screen_stays_available_and_can_be_swiped_in_either_direction() {
        let mut config = NexusConfig::default();
        let screens: Vec<_> = config.screens().collect();
        for screen in screens.into_iter().rev() {
            config.set_visible(screen, false);
        }
        assert_eq!(config.visible_screens().collect::<Vec<_>>(), [NexusScreen::Custom(0)]);
        let mut screen = Screen::default();
        screen.swipe(&config, Swipe::Left);
        screen.swipe(&config, Swipe::Right);
        assert_eq!(screen, Screen::default());
    }
}
