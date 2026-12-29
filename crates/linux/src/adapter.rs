//! Linux `xdg-desktop-portal` ScreenCast + PipeWire frame capture backend and preview component.

use std::collections::HashMap;
use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use nsh_core::JsonValue;
use nsh_core::element::codes;
use nsh_platform_linux::{ComponentContext, ComponentFactory, Components, NativeComponent, gtk4};
use nsh_screen_capture::portal::{
    PORTAL_BUS_NAME, PORTAL_CALL_TIMEOUT, PORTAL_CLOSE_TIMEOUT, PORTAL_MONITOR_SOURCE_ID, PORTAL_OBJECT_PATH,
    PORTAL_WINDOW_SOURCE_ID, REQUEST_INTERFACE, SCREENCAST_INTERFACE, SESSION_INTERFACE, SpaVideoPixelFormat,
    create_screencast_session, extract_spa_video_frame_rgba, probe_screencast_portal, request_object_path,
    resolve_portal_source_types,
};
use nsh_screen_capture::{
    CaptureError, CapturePermissionStatus, CaptureSource, CaptureSourceKind, PREVIEW_COMPONENT_NAME,
    RawRgbaFrame, ScreenCaptureBackend, decode_frame_prop, set_backend,
};
use pipewire as pw;
use pw::spa::param::ParamType;
use pw::spa::param::format::{MediaSubtype, MediaType};
use pw::spa::param::format_utils::parse_format;
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Property, PropertyFlags, Value as SpaValue};
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Id};
use zbus::zvariant::{OwnedFd as ZbusOwnedFd, OwnedObjectPath, OwnedValue, Value};

static REQUEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let seq = REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

/// Linux screen capture backend driven by `org.freedesktop.portal.ScreenCast` and PipeWire.
#[derive(Debug, Default)]
pub struct LinuxPortalPipeWireBackend;

impl ScreenCaptureBackend for LinuxPortalPipeWireBackend {
    fn available(&self) -> bool {
        probe_screencast_portal().available
    }

    fn permission_status(&self) -> CapturePermissionStatus {
        if self.available() {
            CapturePermissionStatus::NotDetermined
        } else {
            CapturePermissionStatus::Unavailable
        }
    }

    fn list_sources(&self) -> Result<Vec<CaptureSource>, CaptureError> {
        let probe = probe_screencast_portal();
        if !probe.available {
            return Err(CaptureError::Unavailable(
                probe
                    .reason
                    .unwrap_or_else(|| "xdg-desktop-portal ScreenCast is unavailable".to_owned()),
            ));
        }
        // Portal ScreenCast selects sources interactively during Start; report portal capability summary.
        let mask = probe.available_source_types.unwrap_or(1);
        let mut sources = Vec::new();
        if mask & 1 != 0 {
            sources.push(CaptureSource {
                id: PORTAL_MONITOR_SOURCE_ID.to_owned(),
                kind: CaptureSourceKind::Display,
                title: "Portal Display Picker".to_owned(),
                width: 0,
                height: 0,
                scale_factor: 1.0,
                is_primary: true,
            });
        }
        if mask & 2 != 0 {
            sources.push(CaptureSource {
                id: PORTAL_WINDOW_SOURCE_ID.to_owned(),
                kind: CaptureSourceKind::Window,
                title: "Portal Window Picker".to_owned(),
                width: 0,
                height: 0,
                scale_factor: 1.0,
                is_primary: false,
            });
        }
        Ok(sources)
    }

    fn capture_raw(
        &self,
        source_id: Option<&str>,
        kind: Option<CaptureSourceKind>,
        include_cursor: bool,
    ) -> Result<RawRgbaFrame, CaptureError> {
        let source_types = resolve_portal_source_types(source_id, kind)?;

        let run_capture = move || -> Result<RawRgbaFrame, CaptureError> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| CaptureError::Io {
                    message: format!("failed to build tokio runtime: {err}"),
                    code: "EIO",
                })?;

            rt.block_on(capture_via_portal_async(source_types, include_cursor))
        };

        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::spawn(run_capture)
                .join()
                .map_err(|_| CaptureError::Unavailable("capture thread panicked".to_owned()))?;
        }

        run_capture()
    }
}

/// Installs [`LinuxPortalPipeWireBackend`] as the process-wide screen capture backend.
pub fn install_backend() {
    set_backend(Some(Arc::new(LinuxPortalPipeWireBackend)));
}

/// Registers the `nsh-screen-capture.preview` GTK4 native component and installs the Linux backend.
pub fn register(components: &Components) {
    install_backend();
    let factory: ComponentFactory = Rc::new(|context: ComponentContext| -> Box<dyn NativeComponent> {
        Box::new(LinuxPreviewComponent::new(context))
    });
    components.register(PREVIEW_COMPONENT_NAME, factory);
}

struct LinuxPreviewComponent {
    _context: ComponentContext,
    widget: gtk4::Picture,
}

impl LinuxPreviewComponent {
    fn new(context: ComponentContext) -> Self {
        let widget = gtk4::Picture::new();
        widget.set_can_shrink(true);
        Self {
            _context: context,
            widget,
        }
    }
}

impl NativeComponent for LinuxPreviewComponent {
    fn widget(&self) -> gtk4::Widget {
        self.widget.clone().into()
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name != "frame" {
            return;
        }
        let Some(val) = value.filter(|v| !v.is_null()) else {
            self.widget.set_paintable(None::<&gtk4::gdk::Paintable>);
            return;
        };
        let Ok((width, height, pixels)) = decode_frame_prop(val) else {
            self.widget.set_paintable(None::<&gtk4::gdk::Paintable>);
            return;
        };
        let (Ok(w), Ok(h), Some(stride)) =
            (i32::try_from(width), i32::try_from(height), (width as usize).checked_mul(4))
        else {
            self.widget.set_paintable(None::<&gtk4::gdk::Paintable>);
            return;
        };
        let bytes = gtk4::glib::Bytes::from_owned(pixels);
        let texture = gtk4::gdk::MemoryTexture::new(w, h, gtk4::gdk::MemoryFormat::R8g8b8a8, &bytes, stride);
        self.widget.set_paintable(Some(&texture));
    }
}

async fn capture_via_portal_async(
    source_types: u32,
    include_cursor: bool,
) -> Result<RawRgbaFrame, CaptureError> {
    let conn = tokio::time::timeout(PORTAL_CALL_TIMEOUT, zbus::Connection::session())
        .await
        .map_err(|_| CaptureError::Io {
            message: "timed out connecting to session D-Bus".to_owned(),
            code: codes::TIMED_OUT,
        })?
        .map_err(|err| CaptureError::Unavailable(format!("failed to connect to session D-Bus: {err}")))?;

    let (session_obj, fd, node_id, width, height) =
        negotiate_portal_stream(&conn, source_types, include_cursor).await?;

    let frame_result =
        tokio::task::spawn_blocking(move || capture_single_pipewire_frame(fd, node_id, width, height))
            .await
            .map_err(|err| CaptureError::Unavailable(format!("PipeWire worker join failed: {err}")))?;

    close_portal_session(&conn, &session_obj).await;
    frame_result
}

async fn close_portal_session(conn: &zbus::Connection, session_obj: &OwnedObjectPath) {
    let _ = tokio::time::timeout(PORTAL_CLOSE_TIMEOUT, async {
        if let Ok(proxy) =
            zbus::Proxy::new(conn, PORTAL_BUS_NAME, session_obj.as_str(), SESSION_INTERFACE).await
        {
            let _ = proxy.call::<_, _, ()>("Close", &()).await;
        }
    })
    .await;
}

async fn subscribe_portal_response(
    conn: &zbus::Connection,
    handle_token: &str,
) -> Result<zbus::proxy::SignalStream<'static>, CaptureError> {
    let req_path = request_object_path(conn, handle_token)?;
    tokio::time::timeout(PORTAL_CALL_TIMEOUT, async {
        let proxy = zbus::Proxy::new(conn, PORTAL_BUS_NAME, req_path.as_str(), REQUEST_INTERFACE)
            .await
            .map_err(|err| CaptureError::Unavailable(format!("Request proxy failed: {err}")))?;
        proxy
            .receive_signal("Response")
            .await
            .map_err(|err| CaptureError::Unavailable(format!("Response stream failed: {err}")))
    })
    .await
    .map_err(|_| CaptureError::Io {
        message: "timed out subscribing to portal Response signal".to_owned(),
        code: codes::TIMED_OUT,
    })?
}

async fn negotiate_portal_stream(
    conn: &zbus::Connection,
    source_types: u32,
    include_cursor: bool,
) -> Result<(OwnedObjectPath, OwnedFd, u32, u32, u32), CaptureError> {
    let create_token = next_token("nsh_sc_create");
    let session_token = next_token("nsh_sc_session");

    // Subscribe to Response BEFORE calling CreateSession to avoid missing fast portal replies.
    let create_stream = subscribe_portal_response(conn, &create_token).await?;
    let _req_path = create_screencast_session(conn, &create_token, &session_token).await?;
    let session_results = wait_portal_response_stream(create_stream).await?;

    let session_handle = session_results
        .get("session_handle")
        .and_then(|v| String::try_from(v.clone()).ok())
        .ok_or_else(|| {
            CaptureError::Unavailable("portal CreateSession returned no session_handle".to_owned())
        })?;
    let session_obj = OwnedObjectPath::try_from(session_handle)
        .map_err(|err| CaptureError::Unavailable(format!("invalid portal session handle: {err}")))?;

    let result = async {
        let screencast = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            zbus::Proxy::new(conn, PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SCREENCAST_INTERFACE),
        )
        .await
        .map_err(|_| CaptureError::Io {
            message: "timed out creating ScreenCast proxy".to_owned(),
            code: codes::TIMED_OUT,
        })?
        .map_err(|err| CaptureError::Unavailable(format!("ScreenCast proxy failed: {err}")))?;

        let cursor_mode: u32 = if include_cursor { 2 } else { 1 };

        let select_token = next_token("nsh_sc_sel");
        let select_stream = subscribe_portal_response(conn, &select_token).await?;
        let mut select_opts: HashMap<&str, Value<'_>> = HashMap::new();
        select_opts.insert("handle_token", Value::from(select_token.as_str()));
        select_opts.insert("types", Value::from(source_types));
        select_opts.insert("multiple", Value::from(false));
        select_opts.insert("cursor_mode", Value::from(cursor_mode));

        let _sel_req: OwnedObjectPath = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            screencast.call("SelectSources", &(&session_obj, select_opts)),
        )
        .await
        .map_err(|_| CaptureError::Io {
            message: "portal SelectSources timed out".to_owned(),
            code: codes::TIMED_OUT,
        })?
        .map_err(|err| CaptureError::Unavailable(format!("SelectSources failed: {err}")))?;
        let _ = wait_portal_response_stream(select_stream).await?;

        let start_token = next_token("nsh_sc_start");
        let start_stream = subscribe_portal_response(conn, &start_token).await?;
        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(start_token.as_str()));
        let _start_req: OwnedObjectPath = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            screencast.call("Start", &(&session_obj, "", start_opts)),
        )
        .await
        .map_err(|_| CaptureError::Io {
            message: "portal Start timed out".to_owned(),
            code: codes::TIMED_OUT,
        })?
        .map_err(|err| CaptureError::Unavailable(format!("Start failed: {err}")))?;
        let start_results = wait_portal_response_stream(start_stream).await?;

        let streams_val = start_results.get("streams").ok_or_else(|| {
            CaptureError::Unavailable("portal Start returned no PipeWire streams".to_owned())
        })?;
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> = Vec::try_from(streams_val.clone())
            .map_err(|err| CaptureError::Unavailable(format!("invalid portal streams payload: {err}")))?;
        let (node_id, stream_props) = streams
            .into_iter()
            .next()
            .ok_or_else(|| CaptureError::Cancelled("no screen capture stream selected".to_owned()))?;

        let (width, height) = stream_props
            .get("size")
            .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
            .map(|(w, h)| (w.max(1) as u32, h.max(1) as u32))
            .unwrap_or((1920, 1080));

        let fd: ZbusOwnedFd = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            screencast.call("OpenPipeWireRemote", &(&session_obj, HashMap::<&str, Value<'_>>::new())),
        )
        .await
        .map_err(|_| CaptureError::Io {
            message: "portal OpenPipeWireRemote timed out".to_owned(),
            code: codes::TIMED_OUT,
        })?
        .map_err(|err| CaptureError::Unavailable(format!("OpenPipeWireRemote failed: {err}")))?;

        Ok((fd.into(), node_id, width, height))
    }
    .await;

    match result {
        Ok((fd, node_id, width, height)) => Ok((session_obj, fd, node_id, width, height)),
        Err(err) => {
            close_portal_session(conn, &session_obj).await;
            Err(err)
        },
    }
}

async fn wait_portal_response_stream(
    mut stream: zbus::proxy::SignalStream<'static>,
) -> Result<HashMap<String, OwnedValue>, CaptureError> {
    let msg = tokio::time::timeout(Duration::from_secs(60), stream.next())
        .await
        .map_err(|_| CaptureError::Io {
            message: "portal response timed out".to_owned(),
            code: codes::TIMED_OUT,
        })?
        .ok_or_else(|| CaptureError::Unavailable("portal request closed unexpectedly".to_owned()))?;

    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|err| CaptureError::Unavailable(format!("failed to decode portal Response: {err}")))?;
    match code {
        0 => Ok(results),
        1 => Err(CaptureError::Cancelled(
            "user cancelled portal screen capture prompt".to_owned(),
        )),
        other => Err(CaptureError::Unavailable(format!(
            "portal screen capture failed with response code {other}"
        ))),
    }
}

struct StreamCaptureState {
    video_info: Option<VideoInfoRaw>,
    fallback_width: u32,
    fallback_height: u32,
    result: Arc<Mutex<Option<Result<RawRgbaFrame, CaptureError>>>>,
}

fn build_video_format_pod() -> Result<Vec<u8>, CaptureError> {
    let obj = SpaValue::Object(Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property {
                key: pw::spa::param::format::FormatProperties::MediaType.as_raw(),
                flags: PropertyFlags::empty(),
                value: SpaValue::Id(Id(MediaType::Video.as_raw())),
            },
            Property {
                key: pw::spa::param::format::FormatProperties::MediaSubtype.as_raw(),
                flags: PropertyFlags::empty(),
                value: SpaValue::Id(Id(MediaSubtype::Raw.as_raw())),
            },
            Property {
                key: pw::spa::param::format::FormatProperties::VideoFormat.as_raw(),
                flags: PropertyFlags::empty(),
                value: SpaValue::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(VideoFormat::BGRA.as_raw()),
                        alternatives: vec![
                            Id(VideoFormat::BGRA.as_raw()),
                            Id(VideoFormat::BGRx.as_raw()),
                            Id(VideoFormat::RGBA.as_raw()),
                            Id(VideoFormat::RGBx.as_raw()),
                        ],
                    },
                ))),
            },
        ],
    });
    PodSerializer::serialize(Cursor::new(Vec::new()), &obj)
        .map(|(buf, _)| buf.into_inner())
        .map_err(|err| CaptureError::Unavailable(format!("failed to serialize SPA format pod: {err}")))
}

use pw::spa::pod::ChoiceValue;

fn capture_single_pipewire_frame(
    fd: OwnedFd,
    node_id: u32,
    expected_width: u32,
    expected_height: u32,
) -> Result<RawRgbaFrame, CaptureError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|err| CaptureError::Unavailable(format!("PipeWire MainLoop failed: {err}")))?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)
        .map_err(|err| CaptureError::Unavailable(format!("PipeWire Context failed: {err}")))?;
    let core = context
        .connect_fd(fd, None)
        .map_err(|err| CaptureError::Unavailable(format!("PipeWire connect_fd failed: {err}")))?;

    let result: Arc<Mutex<Option<Result<RawRgbaFrame, CaptureError>>>> = Arc::new(Mutex::new(None));
    let state = StreamCaptureState {
        video_info: None,
        fallback_width: expected_width,
        fallback_height: expected_height,
        result: result.clone(),
    };
    let loop_weak_param = mainloop.downgrade();
    let loop_weak_process = mainloop.downgrade();
    let loop_weak_state = mainloop.downgrade();
    let loop_weak_timer = mainloop.downgrade();
    let result_timer = result.clone();

    let timer = mainloop.loop_().add_timer(move |_| {
        if let Ok(mut guard) = result_timer.lock()
            && guard.is_none()
        {
            *guard = Some(Err(CaptureError::Io {
                message: "timed out waiting for PipeWire screen capture frame".to_owned(),
                code: codes::TIMED_OUT,
            }));
        }
        if let Some(ml) = loop_weak_timer.upgrade() {
            ml.quit();
        }
    });
    let _ = timer.update_timer(Some(Duration::from_secs(10)), None);

    let stream = pw::stream::StreamBox::new(
        &core,
        "nsh-screen-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|err| CaptureError::Unavailable(format!("PipeWire Stream failed: {err}")))?;

    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, user_data, _old, new_state| {
            if let pw::stream::StreamState::Error(msg) = new_state {
                if let Ok(mut guard) = user_data.result.lock()
                    && guard.is_none()
                {
                    *guard = Some(Err(CaptureError::Unavailable(format!("PipeWire stream error: {msg}"))));
                }
                if let Some(ml) = loop_weak_state.upgrade() {
                    ml.quit();
                }
            }
        })
        .param_changed(move |_, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != ParamType::Format.as_raw() {
                return;
            }
            if let Ok((MediaType::Video, MediaSubtype::Raw)) = parse_format(param) {
                let mut info = VideoInfoRaw::new();
                if info.parse(param).is_ok() {
                    user_data.video_info = Some(info);
                } else {
                    let _ = &loop_weak_param;
                }
            }
        })
        .process(move |stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let chunk = data.chunk();
            let chunk_flags = chunk.flags().bits() as u32;
            let offset = chunk.offset();
            let size = chunk.size();
            let stride = chunk.stride();
            let Some(slice) = data.data() else {
                return;
            };

            let (width, height, format) = match &user_data.video_info {
                Some(info) => (info.size().width, info.size().height, info.format()),
                None => (user_data.fallback_width, user_data.fallback_height, VideoFormat::BGRA),
            };
            let pixel_format = match format {
                VideoFormat::RGBA => SpaVideoPixelFormat::Rgba,
                VideoFormat::RGBx => SpaVideoPixelFormat::Rgbx,
                VideoFormat::BGRx => SpaVideoPixelFormat::Bgrx,
                _ => SpaVideoPixelFormat::Bgra,
            };
            let Some(rgba) = extract_spa_video_frame_rgba(
                slice,
                chunk_flags,
                offset,
                size,
                stride,
                width,
                height,
                pixel_format,
            ) else {
                return;
            };

            if let Ok(mut guard) = user_data.result.lock() {
                *guard = Some(Ok(RawRgbaFrame {
                    width,
                    height,
                    pixels: rgba,
                    timestamp_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs_f64() * 1000.0)
                        .unwrap_or(0.0),
                }));
            }
            if let Some(ml) = loop_weak_process.upgrade() {
                ml.quit();
            }
        })
        .register()
        .map_err(|err| CaptureError::Unavailable(format!("PipeWire listener failed: {err}")))?;

    let pod_bytes = build_video_format_pod()?;
    let pod = Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| CaptureError::Unavailable("failed to parse serialized SPA pod".to_owned()))?;
    let mut params = [pod];

    stream
        .connect(
            pw::spa::utils::Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|err| CaptureError::Unavailable(format!("PipeWire stream connect failed: {err}")))?;

    mainloop.run();

    result
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
        .unwrap_or_else(|| Err(CaptureError::Unavailable("PipeWire stream produced no frame".to_owned())))
}
