use i_slint_core::{input::TouchPhase, lengths::LogicalPoint, platform::InternalEvent};
use slint::platform::{
    Platform, PlatformError, WindowAdapter, WindowEvent, software_renderer::MinimalSoftwareWindow,
};
use slint::{ComponentHandle, PhysicalSize};
use std::{cell::Cell, rc::Rc, time::Duration};

slint::slint! {
    #[edition = "1.19"]
    export component TouchPage inherits Window {
        out property <length> page-y: page.content-y;
        out property <length> row-x: row.content-x;
        out property <int> taps;
        page := Flickable {
            content-width: self.width; content-height: 1200px;
            row := Flickable {
                y: 80px; width: 360px; height: 160px;
                content-width: 1200px; content-height: self.height;
                TouchArea { clicked => { root.taps += 1; } }
            }
            TouchArea {
                y: 260px; width: 360px; height: 300px;
                clicked => { root.taps += 1; }
            }
        }
    }
}

#[derive(Clone, Default)]
struct Clock(Rc<Cell<u64>>);

impl Platform for Clock {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(Default::default()))
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.0.get())
    }
}

#[test]
fn nested_touch_keeps_the_first_axis_and_cancels_taps() {
    use TouchPhase::{Ended, Moved, Started};
    let clock = Clock::default();
    slint::platform::set_platform(Box::new(clock.clone())).unwrap();
    let page = TouchPage::new().unwrap();
    let window = page.window();
    window.set_size(PhysicalSize::new(360, 640));
    page.show().unwrap();
    window.take_snapshot().unwrap();
    let touch = |ms, phase, x, y| {
        clock.0.set(ms);
        slint::platform::update_timers_and_animations();
        window.dispatch_event(WindowEvent::internal(InternalEvent::Touch {
            id: 0,
            position: LogicalPoint::new(x, y),
            phase,
            event_time: None,
            history: Default::default(),
        }));
    };
    touch(1, Started, 260., 180.);
    touch(17, Moved, 208., 161.);
    assert!(page.get_row_x() < -30.);
    touch(33, Moved, 190., 90.);
    assert_eq!(page.get_page_y(), 0.);
    touch(49, Ended, 190., 90.);
    touch(65, Started, 210., 180.);
    let x = page.get_row_x();
    touch(81, Moved, 190., 128.);
    touch(97, Moved, 100., 110.);
    assert_eq!(page.get_row_x(), x);
    assert!(page.get_page_y() < -40.);
    touch(113, Ended, 100., 110.);
    touch(129, Started, 190., 310.);
    let y = page.get_page_y();
    touch(800, Moved, 184., 255.);
    assert!(page.get_page_y() < y - 30.);
    touch(816, Ended, 184., 255.);
    assert_eq!(page.get_taps(), 0);
    touch(832, Started, 110., 200.);
    touch(864, Ended, 110., 200.);
    assert_eq!(page.get_taps(), 1);
}
