//! GPUI tests: the icon overlays programs register are drawn over the items they claim, and only
//! while the setting is on (`explorer/overlays.rs`). The overlay host is the test binary itself
//! (`overlay_host.rs`): `versioned*` files are claimed by one identifier, `changed*` by another.

use gpui::{px, size};

use super::*;
use crate::explorer::drawn;
use crate::settings::{Settings, SettingsStore};

const DIR: &str = r"C:\overlaid";

fn change_settings(cx: &mut VisualTestContext, f: impl FnOnce(&mut Settings)) {
    cx.update(|_, cx| SettingsStore::global(cx).update(cx, |s, cx| s.update(f, cx)));
    cx.run_until_parked();
}

fn open(cx: &mut TestAppContext) -> (Entity<Explorer>, &mut VisualTestContext) {
    let fs = FakeFs::new();
    fs.insert_dir(
        DIR,
        vec![
            file("versioned.txt", 1),
            file("changed.txt", 1),
            file("plain.txt", 1),
        ],
    );
    let (view, cx) = setup(cx, fs, Arc::new(FakeShell::default()), DIR);
    cx.simulate_resize(size(px(1200.), px(800.)));
    wait_until(cx, &view, "load", loaded(DIR));
    (view, cx)
}

/// What a frame drew of each item.
fn frame(cx: &mut VisualTestContext) -> drawn::Drawn {
    drawn::take();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    drawn::take()
}

fn overlaid(marks: &drawn::Drawn, name: &str) -> bool {
    marks.get(name).is_some_and(|m| m.contains("icon overlay"))
}

/// With the setting on, the items an identifier claims wear its picture, the others none.
#[gpui::test]
fn claimed_items_wear_their_overlay(cx: &mut TestAppContext) {
    let (view, cx) = open(cx);
    change_settings(cx, |s| s.icon_overlays = true);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let marks = frame(cx);
        if overlaid(&marks, "versioned.txt") && overlaid(&marks, "changed.txt") {
            assert!(!overlaid(&marks, "plain.txt"), "{marks:?}");
            break;
        }
        assert!(Instant::now() < deadline, "no overlays drawn: {marks:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(view);
}

/// Off, which is how it starts, nothing is asked of the host and nothing is drawn.
#[gpui::test]
fn nothing_is_drawn_while_the_setting_is_off(cx: &mut TestAppContext) {
    let (view, cx) = open(cx);
    assert!(!cx.update(|_, cx| SettingsStore::global(cx).read(cx).settings.icon_overlays));
    for _ in 0..20 {
        let marks = frame(cx);
        assert!(!overlaid(&marks, "versioned.txt"), "{marks:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(view);
}
