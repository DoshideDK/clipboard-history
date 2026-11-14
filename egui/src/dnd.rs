//! Drag-and-drop of images out of the window into other apps.
//!
//! Images are dragged as files, offering the same mime types as cosmic-files.
//!
//! Only Wayland is supported: winit doesn't expose what we need, so we attach
//! our own event queue to its connection to track pointer serials and serve
//! the drag's data source.

use ringboard_sdk::ui_actor::CommandError;

#[cfg(feature = "wayland")]
pub use self::wayland::Dnd;

#[cfg(not(feature = "wayland"))]
pub struct Dnd(());

#[cfg(not(feature = "wayland"))]
impl Dnd {
    pub const fn new(_: &eframe::CreationContext<'_>) -> Option<Self> {
        None
    }

    /// Returns whether a drag was started.
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
    pub const fn start_drag(&self, _: u64) -> Result<bool, CommandError> {
        Ok(false)
    }
}

#[cfg(feature = "wayland")]
mod wayland {
    use std::{
        cell::RefCell,
        env,
        fmt::Write as _,
        fs,
        fs::File,
        io,
        io::Write,
        os::unix::ffi::OsStrExt,
        path::PathBuf,
        sync::{
            Arc, Mutex, PoisonError,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        thread::JoinHandle,
    };

    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use ringboard_sdk::{
        DatabaseReader, EntryReader,
        core::{IoErr, dirs::data_dir, protocol::MimeType},
    };
    use wayland_client::{
        Connection, Dispatch, Proxy, QueueHandle, WEnum,
        backend::{Backend, ObjectId},
        event_created_child,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{
            wl_callback::WlCallback,
            wl_data_device::{self, WlDataDevice},
            wl_data_device_manager::{DndAction, WlDataDeviceManager},
            wl_data_offer::WlDataOffer,
            wl_data_source::{self, WlDataSource},
            wl_pointer::{self, WlPointer},
            wl_registry::WlRegistry,
            wl_seat::{self, WlSeat},
            wl_surface::WlSurface,
        },
    };

    use super::CommandError;

    pub struct Dnd {
        conn: Connection,
        qh: QueueHandle<State>,
        manager: WlDataDeviceManager,
        surface: WlSurface,
        shared: Arc<Shared>,
        device: RefCell<Option<(WlSeat, WlDataDevice)>>,
        thread: Option<JoinHandle<()>>,
    }

    #[derive(Default)]
    struct Shared {
        stop: AtomicBool,
        /// The currently held pointer button press, if any.
        grab: Mutex<Option<Grab>>,
    }

    struct Grab {
        serial: u32,
        seat: WlSeat,
    }

    const FILE_MIMES: [&str; 5] = [
        "text/plain",
        "text/plain;charset=utf-8",
        "UTF8_STRING",
        "text/uri-list",
        "x-special/gnome-copied-files",
    ];

    struct Files {
        text_plain: Box<[u8]>,
        uri_list: Box<str>,
        gnome_copied_files: Box<str>,
    }

    struct State {
        shared: Arc<Shared>,
        selection_offer: Option<WlDataOffer>,
        dnd_offer: Option<WlDataOffer>,
    }

    impl Dnd {
        pub fn new(cc: &eframe::CreationContext<'_>) -> Option<Self> {
            let RawDisplayHandle::Wayland(display) = cc.display_handle().ok()?.as_raw() else {
                return None;
            };
            let RawWindowHandle::Wayland(window) = cc.window_handle().ok()?.as_raw() else {
                return None;
            };

            // SAFETY: the display and surface are owned by winit and outlive the app, which
            // stops our thread when dropped.
            let conn = Connection::from_backend(unsafe {
                Backend::from_foreign_display(display.display.as_ptr().cast())
            });
            let surface = WlSurface::from_id(
                &conn,
                unsafe {
                    ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())
                }
                .ok()?,
            )
            .ok()?;

            let (globals, mut queue) = registry_queue_init::<State>(&conn)
                .inspect_err(|e| eprintln!("Drag-and-drop unavailable: {e}"))
                .ok()?;
            let qh = queue.handle();
            let manager = globals
                .bind::<WlDataDeviceManager, _, _>(&qh, 3..=3, ())
                .inspect_err(|e| eprintln!("Drag-and-drop unavailable: {e}"))
                .ok()?;
            globals.contents().with_list(|list| {
                for global in list.iter().filter(|g| g.interface == "wl_seat") {
                    globals.registry().bind::<WlSeat, _, _>(
                        global.name,
                        global.version.min(5),
                        &qh,
                        AtomicBool::new(false),
                    );
                }
            });

            let shared = Arc::new(Shared::default());
            let thread = thread::spawn({
                let shared = shared.clone();
                move || {
                    let mut state = State {
                        shared,
                        selection_offer: None,
                        dnd_offer: None,
                    };
                    while !state.shared.stop.load(Ordering::Relaxed) {
                        if let Err(e) = queue.blocking_dispatch(&mut state) {
                            eprintln!("Drag-and-drop thread failed: {e}");
                            break;
                        }
                    }
                }
            });

            Some(Self {
                conn,
                qh,
                manager,
                surface,
                shared,
                device: RefCell::new(None),
                thread: Some(thread),
            })
        }

        /// Returns whether a drag was started.
        pub fn start_drag(&self, id: u64) -> Result<bool, CommandError> {
            let Some(Grab { serial, seat }) = self
                .shared
                .grab
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            else {
                return Ok(false);
            };

            let (file, mime) = load(id)?;

            let mut device = self.device.borrow_mut();
            if let Some((_, old)) = device.take_if(|(s, _)| *s != seat) {
                old.release();
            }
            let (_, device) = device.get_or_insert_with(|| {
                let device = self.manager.get_data_device(&seat, &self.qh, ());
                (seat, device)
            });

            let files = export_image(id, &file, &mime)
                .map_io_err(|| format!("Failed to export image {id} for drag-and-drop."))?;
            let source = self.manager.create_data_source(&self.qh, files);
            for mime in FILE_MIMES {
                source.offer(mime.to_string());
            }
            source.set_actions(DndAction::Copy);
            device.start_drag(Some(&source), &self.surface, None, serial);
            let _ = self.conn.flush();

            Ok(true)
        }
    }

    impl Drop for Dnd {
        fn drop(&mut self) {
            self.shared.stop.store(true, Ordering::Relaxed);
            // Wake up the thread.
            self.conn.display().sync(&self.qh, ());
            let _ = self.conn.flush();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn load(id: u64) -> Result<(File, MimeType), CommandError> {
        let mut dir = data_dir();
        let mut database = DatabaseReader::open(&mut dir)?;
        let mut reader = EntryReader::open(&mut dir)?;

        // SAFETY: the ID comes from a previously loaded entry.
        let entry = unsafe { database.get(id)? };
        let file = entry.to_file(&mut reader)?;
        let mime = file.mime_type()?;
        Ok((file.into_inner(), mime))
    }

    /// Copies the image into the cache directory with a proper file extension
    /// and returns the payloads pointing to it.
    fn export_image(id: u64, mut file: &File, mime: &str) -> io::Result<Files> {
        let mut path = env::var_os("XDG_CACHE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no cache directory"))?;
        path.push("clipboard-history/dnd");
        fs::create_dir_all(&path)?;

        let extension = {
            let subtype = mime.strip_prefix("image/").unwrap_or_default();
            let subtype = subtype.split([';', '+']).next().unwrap_or_default();
            match subtype {
                "jpeg" => "jpg",
                s if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()) => s,
                _ => "bin",
            }
        };
        path.push(format!("ringboard-{id}.{extension}"));
        io::copy(&mut file, &mut File::create(&path)?)?;

        let mut uri = String::from("file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                uri.push(char::from(b));
            } else {
                write!(uri, "%{b:02X}").unwrap();
            }
        }
        Ok(Files {
            gnome_copied_files: format!("copy\n{uri}").into(),
            uri_list: format!("{uri}\r\n").into(),
            text_plain: path.into_os_string().into_encoded_bytes().into(),
        })
    }

    impl Dispatch<WlSeat, AtomicBool> for State {
        fn event(
            _: &mut Self,
            seat: &WlSeat,
            event: wl_seat::Event,
            has_pointer: &AtomicBool,
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(capabilities),
            } = event
                && capabilities.contains(wl_seat::Capability::Pointer)
                && !has_pointer.swap(true, Ordering::Relaxed)
            {
                seat.get_pointer(qh, seat.clone());
            }
        }
    }

    impl Dispatch<WlPointer, WlSeat> for State {
        fn event(
            this: &mut Self,
            _: &WlPointer,
            event: wl_pointer::Event,
            seat: &WlSeat,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let grab = match event {
                wl_pointer::Event::Button {
                    serial,
                    state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                    ..
                } => Some(Grab {
                    serial,
                    seat: seat.clone(),
                }),
                wl_pointer::Event::Button { .. } | wl_pointer::Event::Leave { .. } => None,
                _ => return,
            };
            *this
                .shared
                .grab
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = grab;
        }
    }

    impl Dispatch<WlDataSource, Files> for State {
        fn event(
            _: &mut Self,
            source: &WlDataSource,
            event: wl_data_source::Event,
            files: &Files,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_data_source::Event::Send { mime_type, fd } => {
                    // These are tiny and therefore can't block on the pipe.
                    let _ = File::from(fd).write_all(match mime_type.as_str() {
                        "text/uri-list" => files.uri_list.as_bytes(),
                        "x-special/gnome-copied-files" => files.gnome_copied_files.as_bytes(),
                        _ => &files.text_plain,
                    });
                }
                wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                    source.destroy();
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlDataDevice, ()> for State {
        event_created_child!(State, WlDataDevice, [
            wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
        ]);

        fn event(
            this: &mut Self,
            _: &WlDataDevice,
            event: wl_data_device::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            // We never accept anything, but offers must still be cleaned up.
            let (slot, offer) = match event {
                wl_data_device::Event::Selection { id } => (&mut this.selection_offer, id),
                wl_data_device::Event::Enter { id, .. } => (&mut this.dnd_offer, id),
                wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                    (&mut this.dnd_offer, None)
                }
                _ => return,
            };
            if let Some(old) = std::mem::replace(slot, offer) {
                old.destroy();
            }
        }
    }

    macro_rules! ignore_events {
        ($($proxy:ty: $data:ty),* $(,)?) => {$(
            impl Dispatch<$proxy, $data> for State {
                fn event(
                    _: &mut Self,
                    _: &$proxy,
                    _: <$proxy as Proxy>::Event,
                    _: &$data,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }
        )*};
    }
    ignore_events!(
        WlRegistry: GlobalListContents,
        WlDataDeviceManager: (),
        WlDataOffer: (),
        WlCallback: (),
    );
}
