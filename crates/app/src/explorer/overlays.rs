//! Icon overlays of the current folder's items: the small pictures programs register to be drawn
//! over a file's icon (a version control program's tick, a sync client's state), as File Explorer
//! draws them.
//!
//! - Off unless the setting is on (`icon_overlays`): the extensions that draw them are third-party
//!   code, loaded in a helper process (`overlay_host.rs`), never in Arke's.
//! - Read on a background thread once the listing completes, and again when it changes, one read
//!   at a time. Only local folders; network locations are skipped like thumbnails.
//! - What the registered identifiers draw is asked once, with the first read.
//! - A read is made of batches ([`BATCH`]): the host ends a batch that hangs, and its items just
//!   have no overlay, while the others' stay.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::entry::EntryKind;
use arke_core::thumbs::Thumbnail;
use gpui::{Context, Entity, RenderImage};

use super::{AppEvent, Explorer, spawn_thread};
use crate::settings::SettingsStore;

/// Items asked about at a time: what a hung extension costs the batch it hangs on.
#[cfg(windows)]
const BATCH: usize = 64;
/// Most items of a folder asked about.
// shortcut: the first of the listing, not the rows drawn; a folder of more than this has no
// overlays on the rest, when that matters ask for the drawn rows only, as `cloud.rs` reads them.
const MAX_ITEMS: usize = 2000;

/// The overlay each item of the folder shown has, by name, as the views look it up.
pub(in crate::explorer) type Marks = Arc<HashMap<Arc<str>, Arc<RenderImage>>>;

/// What one read found.
#[derive(Default)]
pub(crate) struct Scan {
    /// The items an identifier claims, with its number.
    found: Vec<(Arc<str>, u32)>,
    /// What each identifier draws; only with the first read.
    pictures: Option<Vec<Option<Thumbnail>>>,
}

/// This tab's icon overlays.
#[derive(Default)]
pub(crate) struct OverlayStates {
    /// Folder the marks belong to
    dir: Option<PathBuf>,
    /// Listing version last read (or being read)
    version: Option<u64>,
    inflight: bool,
    /// What each identifier draws, once the host said.
    pictures: Option<Vec<Option<Arc<RenderImage>>>>,
    marks: Marks,
}

impl OverlayStates {
    /// The marks of the current folder's items, to look up while drawing rows.
    pub(in crate::explorer) fn snapshot(&self) -> Marks {
        Arc::clone(&self.marks)
    }

    /// The marks `scan` makes, with the pictures the identifiers draw.
    fn marks_of(&self, found: Vec<(Arc<str>, u32)>) -> Marks {
        let Some(pictures) = &self.pictures else {
            return Marks::default();
        };
        let marks: HashMap<_, _> = found
            .into_iter()
            .filter_map(|(name, at)| {
                let picture = pictures.get(usize::try_from(at).ok()?)?.clone()?;
                Some((name, picture))
            })
            .collect();
        Arc::new(marks)
    }
}

impl Explorer {
    /// Follows the setting; the next render reads or drops the overlays.
    pub(super) fn on_overlay_setting(
        &mut self,
        settings: Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) {
        let on = settings.read(cx).settings.icon_overlays;
        if self.display.icon_overlays != on {
            self.display.icon_overlays = on;
            cx.notify();
        }
    }

    /// Before each render: read the current folder's overlays when it is new or changed.
    pub(super) fn sync_overlays(&mut self, cx: &mut Context<Self>) {
        if !self.display.icon_overlays || !cfg!(windows) {
            if self.overlays.dir.is_some() {
                self.overlays = OverlayStates::default();
            }
            return;
        }
        let Some(model) = self.model.as_ref() else {
            return;
        };
        // Compared in place: the usual frame (same folder, read) copies no path.
        if self.overlays.dir.as_deref() != Some(model.path.as_path()) {
            self.overlays.dir = Some(model.path.clone());
            self.overlays.version = None;
            self.overlays.inflight = false;
            self.overlays.marks = Marks::default();
        }
        if !model.complete || self.overlays.inflight || self.overlays.version == Some(model.version)
        {
            return;
        }
        if arke_core::site::off_disk(&model.path)
            || !self.media.update(cx, |m, _| m.media_allowed(&model.path))
        {
            return;
        }
        let (dir, version) = (model.path.clone(), model.version);
        let names: Vec<Arc<str>> = model
            .entries
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Dir | EntryKind::File))
            .filter(|e| !e.is_cloud_placeholder())
            .take(MAX_ITEMS)
            .map(|e| Arc::clone(&e.name))
            .collect();
        let need_pictures = self.overlays.pictures.is_none();
        self.overlays.version = Some(version);
        self.overlays.inflight = true;
        let tx = self.events_tx.clone();
        spawn_thread("overlay-scan", move || {
            let scan = ask_host(&dir, &names, need_pictures);
            let _ = tx.send(AppEvent::Overlays { dir, scan });
        });
    }

    pub(super) fn handle_overlay_scan(&mut self, dir: &Path, scan: Scan, cx: &mut Context<Self>) {
        if self.overlays.dir.as_deref() != Some(dir) {
            return;
        }
        self.overlays.inflight = false;
        if let Some(pictures) = scan.pictures {
            self.overlays.pictures = Some(
                pictures
                    .into_iter()
                    .map(|t| t.and_then(crate::media::to_render_image))
                    .collect(),
            );
        }
        self.overlays.marks = self.overlays.marks_of(scan.found);
        // Repaint either way: the listing may have changed again while reading.
        cx.notify();
    }
}

/// Asks the overlay host what draws over `names`, items of `dir`. Background thread.
#[cfg(windows)]
fn ask_host(dir: &Path, names: &[Arc<str>], need_pictures: bool) -> Scan {
    use crate::overlay_host as host;
    let mut scan = Scan::default();
    if need_pictures {
        match host::pictures() {
            Ok(Some(pictures)) => {
                log::info!(
                    "overlay host: {} identifiers: {}",
                    pictures.names.len(),
                    pictures.names.join(", ")
                );
                scan.pictures = Some(pictures.icons);
            }
            // It stalled: nothing is drawn until the next read asks again.
            Ok(None) => return scan,
            Err(e) => {
                log::warn!("{e}");
                return scan;
            }
        }
    }
    for batch in names.chunks(BATCH) {
        let paths: Vec<PathBuf> = batch.iter().map(|name| dir.join(&**name)).collect();
        match host::claims(&paths) {
            Ok(Some(claims)) => scan.found.extend(
                batch
                    .iter()
                    .zip(claims)
                    .filter_map(|(name, claim)| Some((Arc::clone(name), claim?))),
            ),
            // The host stalled on one of them: this batch has no overlays.
            Ok(None) => {}
            Err(e) => {
                log::warn!("{e}");
                break;
            }
        }
    }
    scan
}

/// There is no overlay host here: nothing draws over the icons.
#[cfg(not(windows))]
fn ask_host(_dir: &Path, _names: &[Arc<str>], _need_pictures: bool) -> Scan {
    Scan::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture() -> Arc<RenderImage> {
        crate::media::to_render_image(Thumbnail {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        })
        .unwrap()
    }

    /// An item gets the picture of the identifier that claims it; one whose identifier draws
    /// nothing, or that no identifier of the host's list has, gets none.
    #[test]
    fn items_get_the_picture_of_the_identifier_that_claims_them() {
        let mut states = OverlayStates::default();
        let found = || {
            vec![
                (Arc::<str>::from("a.txt"), 0),
                (Arc::from("b.txt"), 1),
                (Arc::from("c.txt"), 7),
            ]
        };
        assert!(
            states.marks_of(found()).is_empty(),
            "none before the host said what they draw"
        );
        states.pictures = Some(vec![Some(picture()), None]);
        let marks = states.marks_of(found());
        assert_eq!(marks.len(), 1);
        assert!(marks.contains_key("a.txt"));
    }
}
