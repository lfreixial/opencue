use std::thread;
use std::time::{Duration, Instant};

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::StandardItem;

use crate::request_window;

pub(crate) struct OpenCueTray;

impl OpenCueTray {
    pub(crate) fn start(at_login: bool) -> Result<Handle<Self>, ksni::Error> {
        // Give the desktop time to start its tray host during sign-in.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match Self.spawn() {
                Err(ksni::Error::Watcher(_) | ksni::Error::WontShow) if at_login && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(250));
                }
                result => return result,
            }
        }
    }
}

impl ksni::Tray for OpenCueTray {
    fn id(&self) -> String {
        "opencue".into()
    }

    fn icon_name(&self) -> String {
        "opencue".into()
    }

    fn title(&self) -> String {
        "OpenCUE".into()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        request_window(String::new());
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open OpenCUE".into(),
                activate: Box::new(|_| request_window(String::new())),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit OpenCUE".into(),
                activate: Box::new(|_| {
                    let _ = slint::quit_event_loop();
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}
