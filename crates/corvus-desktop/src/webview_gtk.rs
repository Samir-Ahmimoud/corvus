//! Ventana ejecutable nativa de escritorio sobre GTK3 + WebKit2GTK 4.1 (`dlopen`).
//!
//! Carga dinámicamente `libgtk-3.so.0` y `libwebkit2gtk-4.1.so.0` en tiempo de ejecución
//! sin requerir cabeceras `-dev` ni `pkg-config` en compilación, abriendo Corvus como
//! una aplicación de escritorio independiente (sin abrir pestañas en el navegador).

/// Configuración de lanzamiento de la ventana nativa WebView.
#[derive(Debug, Clone)]
pub struct NativeWindowConfig {
    pub title: String,
    pub url: String,
    pub width: i32,
    pub height: i32,
    pub icon_svg: &'static str,
    pub icon_png: &'static [u8],
}

/// Determina si debe desactivarse el renderizador DMABuf en WebKit2GTK para evitar fallos SIGSEGV en Mesa/GBM.
#[must_use]
pub fn should_disable_dmabuf_renderer_from(
    explicit_dmabuf: Option<&str>,
    force_gpu: Option<&str>,
) -> bool {
    explicit_dmabuf.is_none() && force_gpu != Some("1")
}

/// Determina si debe aplicarse `WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER` (`2`) en los ajustes del WebView.
#[must_use]
pub fn should_disable_hw_accel_from(force_gpu: Option<&str>, force_dmabuf: Option<&str>) -> bool {
    force_gpu != Some("1") && force_dmabuf != Some("1")
}

/// Configura las variables de estabilidad WebKit2GTK en Linux durante el arranque monohilo antes de lanzar hilos.
pub fn configure_linux_webview_env_before_threads() {
    #[cfg(target_os = "linux")]
    {
        let explicit_dmabuf = std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER").ok();
        let force_gpu = std::env::var("CORVUS_WEBKIT_GPU").ok();
        if should_disable_dmabuf_renderer_from(explicit_dmabuf.as_deref(), force_gpu.as_deref()) {
            // SAFETY: Se invoca exclusivamente al inicio de `main()` cuando el proceso aún es monohilo
            // (antes de inicializar Tokio u otros hilos).
            unsafe {
                std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn escape_html_attr(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(any(target_os = "linux", test))]
fn build_recovery_html(url: &str) -> String {
    let safe_url = escape_html_attr(url);
    format!(
        r#"<!DOCTYPE html>
<html lang="es">
<head>
<meta charset="utf-8">
<title>Corvus ADE — Recuperación WebView</title>
<style>
  html, body {{
    margin: 0;
    padding: 0;
    height: 100%;
    background: #17120f;
    color: #f5ede0;
    font-family: system-ui, -apple-system, sans-serif;
    display: flex;
    align-items: center;
    justify-content: center;
  }}
  .card {{
    max-width: 520px;
    padding: 28px 32px;
    border-radius: 14px;
    background: #1e1713;
    border: 1px solid #3c2f27;
    box-shadow: 0 20px 48px rgba(0, 0, 0, 0.45);
  }}
  h1 {{ margin: 0 0 12px; font-size: 19px; color: #f5ede0; }}
  p {{ margin: 0 0 14px; line-height: 1.55; font-size: 14px; color: #cbbfa9; }}
  code {{
    padding: 2px 6px;
    border-radius: 5px;
    background: #17120f;
    color: #e5b24c;
    font-size: 13px;
  }}
  .btn {{
    display: inline-block;
    margin-top: 6px;
    padding: 10px 16px;
    border-radius: 8px;
    background: #d97248;
    color: #17120f;
    font-weight: 600;
    font-size: 14px;
    text-decoration: none;
  }}
</style>
</head>
<body>
  <div class="card">
    <h1>WebKitWebProcess se detuvo inesperadamente</h1>
    <p>Se agotaron los reintentos automáticos de recuperación del motor gráfico interno.</p>
    <p>Puedes reintentar la conexión local o abrir la interfaz en tu navegador ejecutando <code>corvus desktop --web</code>.</p>
    <a class="btn" href="{safe_url}">Reintentar carga local</a>
  </div>
</body>
</html>"#
    )
}

#[cfg(any(target_os = "linux", test))]
fn extract_loopback_origin(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    if parsed.scheme() != "http" || parsed.host_str() != Some("127.0.0.1") {
        return None;
    }
    let port = parsed.port()?;
    Some(format!("http://127.0.0.1:{port}/"))
}

#[cfg(any(target_os = "linux", test))]
fn should_allow_permission_request(
    current_uri: Option<&str>,
    allowed_origin_prefix: Option<&str>,
    request_type_name: Option<&str>,
) -> bool {
    let (Some(origin), Some(uri), Some(type_name)) =
        (allowed_origin_prefix, current_uri, request_type_name)
    else {
        return false;
    };
    if type_name != "WebKitUserMediaPermissionRequest" {
        return false;
    }
    extract_loopback_origin(uri).as_deref() == Some(origin)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, c_char, c_int, c_uchar, c_uint, c_ulong, c_void};
    use std::io::Write;
    use std::ptr;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use anyhow::{Context, Result, anyhow, bail};

    use super::{
        NativeWindowConfig, build_recovery_html, extract_loopback_origin,
        should_allow_permission_request, should_disable_hw_accel_from,
    };

    const WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER: c_int = 2;
    const MAX_WEB_PROCESS_RELOADS: usize = 2;

    #[repr(C)]
    struct GdkRgba {
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    }

    type FnSetPrgname = unsafe extern "C" fn(*const c_char);
    type FnSignalConnectData = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *const c_void,
        *mut c_void,
        *const c_void,
        c_uint,
    ) -> c_ulong;
    type FnGtkInitCheck = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> c_int;
    type FnGtkWindowNew = unsafe extern "C" fn(c_int) -> *mut c_void;
    type FnGtkWindowSetTitle = unsafe extern "C" fn(*mut c_void, *const c_char);
    type FnGtkWindowSetDefaultSize = unsafe extern "C" fn(*mut c_void, c_int, c_int);
    type FnGtkWindowSetIconFromFile =
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_void) -> c_int;
    type FnGtkWindowSetIconName = unsafe extern "C" fn(*mut c_void, *const c_char);
    type FnGtkContainerAdd = unsafe extern "C" fn(*mut c_void, *mut c_void);
    type FnGtkWidgetShowAll = unsafe extern "C" fn(*mut c_void);
    type FnGtkMain = unsafe extern "C" fn();
    type FnGtkMainQuit = unsafe extern "C" fn();

    type FnWebkitWebViewNew = unsafe extern "C" fn() -> *mut c_void;
    type FnWebkitWebViewLoadUri = unsafe extern "C" fn(*mut c_void, *const c_char);
    type FnWebkitWebViewGetUri = unsafe extern "C" fn(*mut c_void) -> *const c_char;
    type FnWebkitWebViewLoadHtml = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);
    type FnWebkitWebViewStopLoading = unsafe extern "C" fn(*mut c_void);
    type FnWebkitWebViewGetSettings = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnWebkitSettingsInt = unsafe extern "C" fn(*mut c_void, c_int);
    type FnWebkitSettingsUserAgentDetails =
        unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);
    type FnWebkitWebViewSetBackgroundColor = unsafe extern "C" fn(*mut c_void, *const GdkRgba);
    type FnWebkitPermissionRequestDecision = unsafe extern "C" fn(*mut c_void);
    type FnWebkitUserMediaIsForDevice = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnWebkitNavigationActionGetRequest = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnWebkitUriRequestGetUri = unsafe extern "C" fn(*mut c_void) -> *const c_char;
    type FnWebkitPolicyDecisionUse = unsafe extern "C" fn(*mut c_void);
    type FnGTypeNameFromInstance = unsafe extern "C" fn(*mut c_void) -> *const c_char;
    type FnGtkSettingsGetDefault = unsafe extern "C" fn() -> *mut c_void;
    type FnGObjectSet = unsafe extern "C" fn(*mut c_void, *const c_char, ...);

    struct LoadedLibs {
        handles: Vec<*mut c_void>,
    }

    impl LoadedLibs {
        fn open() -> Result<Self> {
            let mut handles = Vec::new();
            for lib in [
                "libglib-2.0.so.0",
                "libgobject-2.0.so.0",
                "libgtk-3.so.0",
                "libwebkit2gtk-4.1.so.0",
            ] {
                let c_lib = CString::new(lib).expect("nombre de librería válido");
                // SAFETY: `c_lib` es una cadena C terminada en NUL; `RTLD_NODELETE` impide descargar
                // registros globales/atexit de GLib, GTK y WebKit2GTK con `dlclose`.
                let handle = unsafe {
                    libc::dlopen(
                        c_lib.as_ptr(),
                        libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
                    )
                };
                if handle.is_null() {
                    // SAFETY: `dlerror` devuelve el último mensaje de error estático/thread-local de dlopen.
                    let err_ptr = unsafe { libc::dlerror() };
                    let detail = if err_ptr.is_null() {
                        "desconocido".to_string()
                    } else {
                        // SAFETY: `err_ptr` es un `const char*` válido devuelto por `dlerror`.
                        unsafe { std::ffi::CStr::from_ptr(err_ptr) }
                            .to_string_lossy()
                            .into_owned()
                    };
                    bail!("No se pudo cargar '{lib}': {detail}");
                }
                handles.push(handle);
            }
            Ok(Self { handles })
        }

        unsafe fn sym<T: Copy>(&self, lib_idx: usize, name: &str) -> Result<T> {
            let handle = *self
                .handles
                .get(lib_idx)
                .ok_or_else(|| anyhow!("Índice de librería inválido {lib_idx}"))?;
            let c_name = CString::new(name)?;
            // SAFETY: `handle` pertenece a `dlopen` abierto con `RTLD_NODELETE` y `c_name` termina en NUL.
            let ptr = unsafe { libc::dlsym(handle, c_name.as_ptr()) };
            if ptr.is_null() {
                bail!("Símbolo faltante en tiempo de ejecución: {name}");
            }
            // SAFETY: `T` es un puntero de función `extern "C" fn` cuya firma coincide con la ABI C de GTK/WebKit2GTK.
            Ok(unsafe { std::mem::transmute_copy(&ptr) })
        }
    }

    struct WebKitApi {
        _libs: LoadedLibs,
        g_set_prgname: FnSetPrgname,
        g_set_application_name: FnSetPrgname,
        g_signal_connect_data: FnSignalConnectData,
        gtk_init_check: FnGtkInitCheck,
        gtk_window_new: FnGtkWindowNew,
        gtk_window_set_title: FnGtkWindowSetTitle,
        gtk_window_set_default_size: FnGtkWindowSetDefaultSize,
        gtk_window_set_icon_from_file: FnGtkWindowSetIconFromFile,
        gtk_window_set_icon_name: Option<FnGtkWindowSetIconName>,
        gtk_container_add: FnGtkContainerAdd,
        gtk_widget_show_all: FnGtkWidgetShowAll,
        gtk_main: FnGtkMain,
        gtk_main_quit: FnGtkMainQuit,
        webkit_web_view_new: FnWebkitWebViewNew,
        webkit_web_view_load_uri: FnWebkitWebViewLoadUri,
        webkit_web_view_get_uri: FnWebkitWebViewGetUri,
        webkit_web_view_load_html: Option<FnWebkitWebViewLoadHtml>,
        webkit_web_view_stop_loading: Option<FnWebkitWebViewStopLoading>,
        webkit_web_view_get_settings: FnWebkitWebViewGetSettings,
        webkit_settings_set_enable_javascript: FnWebkitSettingsInt,
        webkit_settings_set_enable_developer_extras: FnWebkitSettingsInt,
        webkit_settings_set_enable_media_stream: Option<FnWebkitSettingsInt>,
        webkit_settings_set_enable_webaudio: Option<FnWebkitSettingsInt>,
        webkit_settings_set_hardware_acceleration_policy: Option<FnWebkitSettingsInt>,
        webkit_settings_set_user_agent_with_application_details:
            Option<FnWebkitSettingsUserAgentDetails>,
        webkit_web_view_set_background_color: Option<FnWebkitWebViewSetBackgroundColor>,
        webkit_permission_request_allow: FnWebkitPermissionRequestDecision,
        webkit_permission_request_deny: FnWebkitPermissionRequestDecision,
        webkit_user_media_permission_is_for_audio_device: Option<FnWebkitUserMediaIsForDevice>,
        webkit_user_media_permission_is_for_video_device: Option<FnWebkitUserMediaIsForDevice>,
        webkit_navigation_action_get_request: Option<FnWebkitNavigationActionGetRequest>,
        webkit_uri_request_get_uri: Option<FnWebkitUriRequestGetUri>,
        webkit_policy_decision_use: Option<FnWebkitPolicyDecisionUse>,
        webkit_policy_decision_ignore: Option<FnWebkitPolicyDecisionUse>,
        g_type_name_from_instance: FnGTypeNameFromInstance,
        gtk_settings_get_default: Option<FnGtkSettingsGetDefault>,
        g_object_set: Option<FnGObjectSet>,
    }

    // SAFETY: Todos los campos son handles inmutables cargados con `RTLD_NODELETE` y punteros de función C globales.
    unsafe impl Send for WebKitApi {}
    // SAFETY: Todos los campos son handles inmutables de solo lectura durante toda la vida del proceso.
    unsafe impl Sync for WebKitApi {}

    static WEBKIT_API: OnceLock<Result<WebKitApi, String>> = OnceLock::new();

    impl WebKitApi {
        fn cached() -> Result<&'static Self> {
            WEBKIT_API
                .get_or_init(|| Self::load().map_err(|err| format!("{err:#}")))
                .as_ref()
                .map_err(|msg| anyhow!("{msg}"))
        }

        fn load() -> Result<Self> {
            let libs = LoadedLibs::open()?;
            // SAFETY: cada símbolo resuelto corresponde a su librería respectiva (0=glib, 1=gobject, 2=gtk3, 3=webkit2gtk).
            unsafe {
                let g_set_prgname: FnSetPrgname = libs.sym(0, "g_set_prgname")?;
                let g_set_application_name: FnSetPrgname = libs.sym(0, "g_set_application_name")?;
                let g_signal_connect_data: FnSignalConnectData =
                    libs.sym(1, "g_signal_connect_data")?;

                let gtk_init_check: FnGtkInitCheck = libs.sym(2, "gtk_init_check")?;
                let gtk_window_new: FnGtkWindowNew = libs.sym(2, "gtk_window_new")?;
                let gtk_window_set_title: FnGtkWindowSetTitle =
                    libs.sym(2, "gtk_window_set_title")?;
                let gtk_window_set_default_size: FnGtkWindowSetDefaultSize =
                    libs.sym(2, "gtk_window_set_default_size")?;
                let gtk_window_set_icon_from_file: FnGtkWindowSetIconFromFile =
                    libs.sym(2, "gtk_window_set_icon_from_file")?;
                let gtk_window_set_icon_name: Option<FnGtkWindowSetIconName> =
                    libs.sym(2, "gtk_window_set_icon_name").ok();
                let gtk_container_add: FnGtkContainerAdd = libs.sym(2, "gtk_container_add")?;
                let gtk_widget_show_all: FnGtkWidgetShowAll = libs.sym(2, "gtk_widget_show_all")?;
                let gtk_main: FnGtkMain = libs.sym(2, "gtk_main")?;
                let gtk_main_quit: FnGtkMainQuit = libs.sym(2, "gtk_main_quit")?;

                let webkit_web_view_new: FnWebkitWebViewNew = libs.sym(3, "webkit_web_view_new")?;
                let webkit_web_view_load_uri: FnWebkitWebViewLoadUri =
                    libs.sym(3, "webkit_web_view_load_uri")?;
                let webkit_web_view_get_uri: FnWebkitWebViewGetUri =
                    libs.sym(3, "webkit_web_view_get_uri")?;
                let webkit_web_view_load_html: Option<FnWebkitWebViewLoadHtml> =
                    libs.sym(3, "webkit_web_view_load_html").ok();
                let webkit_web_view_stop_loading: Option<FnWebkitWebViewStopLoading> =
                    libs.sym(3, "webkit_web_view_stop_loading").ok();
                let webkit_web_view_get_settings: FnWebkitWebViewGetSettings =
                    libs.sym(3, "webkit_web_view_get_settings")?;
                let webkit_settings_set_enable_javascript: FnWebkitSettingsInt =
                    libs.sym(3, "webkit_settings_set_enable_javascript")?;
                let webkit_settings_set_enable_developer_extras: FnWebkitSettingsInt =
                    libs.sym(3, "webkit_settings_set_enable_developer_extras")?;
                let webkit_settings_set_enable_media_stream: Option<FnWebkitSettingsInt> =
                    libs.sym(3, "webkit_settings_set_enable_media_stream").ok();
                let webkit_settings_set_enable_webaudio: Option<FnWebkitSettingsInt> =
                    libs.sym(3, "webkit_settings_set_enable_webaudio").ok();
                let webkit_settings_set_hardware_acceleration_policy: Option<FnWebkitSettingsInt> =
                    libs.sym(3, "webkit_settings_set_hardware_acceleration_policy")
                        .ok();
                let webkit_settings_set_user_agent_with_application_details: Option<
                    FnWebkitSettingsUserAgentDetails,
                > = libs
                    .sym(3, "webkit_settings_set_user_agent_with_application_details")
                    .ok();
                let webkit_web_view_set_background_color: Option<
                    FnWebkitWebViewSetBackgroundColor,
                > = libs.sym(3, "webkit_web_view_set_background_color").ok();
                let webkit_permission_request_allow: FnWebkitPermissionRequestDecision =
                    libs.sym(3, "webkit_permission_request_allow")?;
                let webkit_permission_request_deny: FnWebkitPermissionRequestDecision =
                    libs.sym(3, "webkit_permission_request_deny")?;
                let webkit_user_media_permission_is_for_audio_device: Option<
                    FnWebkitUserMediaIsForDevice,
                > = libs
                    .sym(3, "webkit_user_media_permission_is_for_audio_device")
                    .ok();
                let webkit_user_media_permission_is_for_video_device: Option<
                    FnWebkitUserMediaIsForDevice,
                > = libs
                    .sym(3, "webkit_user_media_permission_is_for_video_device")
                    .ok();
                let webkit_navigation_action_get_request: Option<
                    FnWebkitNavigationActionGetRequest,
                > = libs.sym(3, "webkit_navigation_action_get_request").ok();
                let webkit_uri_request_get_uri: Option<FnWebkitUriRequestGetUri> =
                    libs.sym(3, "webkit_uri_request_get_uri").ok();
                let webkit_policy_decision_use: Option<FnWebkitPolicyDecisionUse> =
                    libs.sym(3, "webkit_policy_decision_use").ok();
                let webkit_policy_decision_ignore: Option<FnWebkitPolicyDecisionUse> =
                    libs.sym(3, "webkit_policy_decision_ignore").ok();
                let g_type_name_from_instance: FnGTypeNameFromInstance =
                    libs.sym(1, "g_type_name_from_instance")?;
                let gtk_settings_get_default: Option<FnGtkSettingsGetDefault> =
                    libs.sym(2, "gtk_settings_get_default").ok();
                let g_object_set: Option<FnGObjectSet> = libs.sym(1, "g_object_set").ok();

                Ok(Self {
                    _libs: libs,
                    g_set_prgname,
                    g_set_application_name,
                    g_signal_connect_data,
                    gtk_init_check,
                    gtk_window_new,
                    gtk_window_set_title,
                    gtk_window_set_default_size,
                    gtk_window_set_icon_from_file,
                    gtk_window_set_icon_name,
                    gtk_container_add,
                    gtk_widget_show_all,
                    gtk_main,
                    gtk_main_quit,
                    webkit_web_view_new,
                    webkit_web_view_load_uri,
                    webkit_web_view_get_uri,
                    webkit_web_view_load_html,
                    webkit_web_view_stop_loading,
                    webkit_web_view_get_settings,
                    webkit_settings_set_enable_javascript,
                    webkit_settings_set_enable_developer_extras,
                    webkit_settings_set_enable_media_stream,
                    webkit_settings_set_enable_webaudio,
                    webkit_settings_set_hardware_acceleration_policy,
                    webkit_settings_set_user_agent_with_application_details,
                    webkit_web_view_set_background_color,
                    webkit_permission_request_allow,
                    webkit_permission_request_deny,
                    webkit_user_media_permission_is_for_audio_device,
                    webkit_user_media_permission_is_for_video_device,
                    webkit_navigation_action_get_request,
                    webkit_uri_request_get_uri,
                    webkit_policy_decision_use,
                    webkit_policy_decision_ignore,
                    g_type_name_from_instance,
                    gtk_settings_get_default,
                    g_object_set,
                })
            }
        }
    }

    struct WebViewLifecycleState {
        url_cstr: CString,
        allowed_origin: Option<String>,
        recovery_html_cstr: CString,
        load_uri: FnWebkitWebViewLoadUri,
        web_view_get_uri: FnWebkitWebViewGetUri,
        load_html: Option<FnWebkitWebViewLoadHtml>,
        stop_loading: Option<FnWebkitWebViewStopLoading>,
        permission_allow: FnWebkitPermissionRequestDecision,
        permission_deny: FnWebkitPermissionRequestDecision,
        user_media_is_for_audio: Option<FnWebkitUserMediaIsForDevice>,
        user_media_is_for_video: Option<FnWebkitUserMediaIsForDevice>,
        navigation_action_get_request: Option<FnWebkitNavigationActionGetRequest>,
        uri_request_get_uri: Option<FnWebkitUriRequestGetUri>,
        policy_decision_use: Option<FnWebkitPolicyDecisionUse>,
        policy_decision_ignore: Option<FnWebkitPolicyDecisionUse>,
        g_type_name_from_instance: FnGTypeNameFromInstance,
        gtk_main_quit: FnGtkMainQuit,
        webview: *mut c_void,
        reload_attempts: AtomicUsize,
        shutting_down: AtomicBool,
    }

    struct LifecyclePtrGuard(*mut WebViewLifecycleState);

    impl Drop for LifecyclePtrGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: El puntero procede de `Box::into_raw` y `gtk_main()` ya finalizó.
                unsafe {
                    drop(Box::from_raw(self.0));
                }
            }
        }
    }

    /// La app solo necesita micrófono para STT: se exige audio y se deniega cualquier vídeo.
    unsafe fn user_media_is_allowed(request: *mut c_void, state: &WebViewLifecycleState) -> bool {
        // SAFETY: `request` es un `WebKitUserMediaPermissionRequest*` válido.
        let wants_audio = match state.user_media_is_for_audio {
            Some(is_audio) => unsafe { is_audio(request) != 0 },
            None => true,
        };
        // SAFETY: `request` es un `WebKitUserMediaPermissionRequest*` válido.
        let wants_video = match state.user_media_is_for_video {
            Some(is_video) => unsafe { is_video(request) != 0 },
            None => false,
        };
        wants_audio && !wants_video
    }

    unsafe extern "C" fn on_permission_request(
        webview: *mut c_void,
        request: *mut c_void,
        user_data: *mut c_void,
    ) -> c_int {
        if request.is_null() || user_data.is_null() {
            return 0;
        }
        // SAFETY: `user_data` apunta al `WebViewLifecycleState` activo mientras vive `GtkWindow`.
        let state = unsafe { &*(user_data as *const WebViewLifecycleState) };

        let current_uri = if !webview.is_null() {
            // SAFETY: `webview` es un `WebKitWebView*` válido en el hilo GTK.
            let uri_ptr = unsafe { (state.web_view_get_uri)(webview) };
            if uri_ptr.is_null() {
                None
            } else {
                // SAFETY: `uri_ptr` es un `const char*` terminado en NUL propiedad de WebKit.
                Some(
                    unsafe { std::ffi::CStr::from_ptr(uri_ptr) }
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        } else {
            None
        };

        // SAFETY: `request` es un `GTypeInstance*` válido (`WebKitPermissionRequest*`).
        let type_name_ptr = unsafe { (state.g_type_name_from_instance)(request) };
        let type_name = if type_name_ptr.is_null() {
            None
        } else {
            // SAFETY: `g_type_name_from_instance` devuelve una cadena C estática registrada en GType.
            Some(
                unsafe { std::ffi::CStr::from_ptr(type_name_ptr) }
                    .to_string_lossy()
                    .into_owned(),
            )
        };

        // SAFETY: `request` es un `WebKitUserMediaPermissionRequest*` válido en el hilo GTK.
        let media_allowed = unsafe { user_media_is_allowed(request, state) };
        if should_allow_permission_request(
            current_uri.as_deref(),
            state.allowed_origin.as_deref(),
            type_name.as_deref(),
        ) && media_allowed
        {
            // SAFETY: `request` es un `WebKitUserMediaPermissionRequest*` válido de la app local loopback.
            unsafe {
                (state.permission_allow)(request);
            }
        } else {
            tracing::warn!(
                "WebKit permission-request denegado (tipo={type_name:?}, uri={current_uri:?})"
            );
            // SAFETY: `request` es un `WebKitPermissionRequest*` válido rechazado por política Zero-Trust.
            unsafe {
                (state.permission_deny)(request);
            }
        }
        1
    }

    /// Reinicia el contador de reintentos cuando una carga termina correctamente.
    unsafe extern "C" fn on_load_changed(
        _webview: *mut c_void,
        load_event: c_int,
        user_data: *mut c_void,
    ) {
        // WEBKIT_LOAD_FINISHED == 3
        if load_event != 3 || user_data.is_null() {
            return;
        }
        // SAFETY: `user_data` apunta al `WebViewLifecycleState` alojado en heap mientras dura `gtk_main()`.
        let state = unsafe { &*(user_data as *const WebViewLifecycleState) };
        state.reload_attempts.store(0, Ordering::SeqCst);
    }

    /// Bloquea cualquier navegación fuera del origen loopback de la app.
    unsafe extern "C" fn on_decide_policy(
        _webview: *mut c_void,
        decision: *mut c_void,
        decision_type: c_int,
        user_data: *mut c_void,
    ) -> c_int {
        // WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION == 0
        if decision_type != 0 || decision.is_null() || user_data.is_null() {
            return 0;
        }
        // SAFETY: `user_data` apunta al `WebViewLifecycleState` alojado en heap mientras dura `gtk_main()`.
        let state = unsafe { &*(user_data as *const WebViewLifecycleState) };
        let (Some(get_request), Some(get_uri), Some(use_decision), Some(ignore_decision)) = (
            state.navigation_action_get_request,
            state.uri_request_get_uri,
            state.policy_decision_use,
            state.policy_decision_ignore,
        ) else {
            return 0;
        };

        // SAFETY: `decision` es un `WebKitNavigationPolicyDecision*` válido en el hilo GTK.
        let request = unsafe { get_request(decision) };
        let uri = if request.is_null() {
            None
        } else {
            // SAFETY: `request` es un `WebKitURIRequest*` válido propiedad de la decisión.
            let uri_ptr = unsafe { get_uri(request) };
            if uri_ptr.is_null() {
                None
            } else {
                // SAFETY: `uri_ptr` es un `const char*` terminado en NUL propiedad de WebKit.
                Some(
                    unsafe { std::ffi::CStr::from_ptr(uri_ptr) }
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        };

        let allowed = match (uri.as_deref(), state.allowed_origin.as_deref()) {
            (Some(target), Some(origin)) => {
                target.starts_with(origin) || target.starts_with("about:") || target.starts_with("data:")
            }
            _ => false,
        };

        // SAFETY: `decision` es un `WebKitPolicyDecision*` válido; se consume exactamente una vez.
        unsafe {
            if allowed {
                use_decision(decision);
            } else {
                tracing::warn!("Navegación externa bloqueada en la ventana nativa: {uri:?}");
                ignore_decision(decision);
            }
        }
        1
    }

    unsafe extern "C" fn on_web_process_terminated(
        webview: *mut c_void,
        reason: c_int,
        user_data: *mut c_void,
    ) {
        if webview.is_null() || user_data.is_null() {
            return;
        }
        // SAFETY: `user_data` apunta al `WebViewLifecycleState` alojado en heap mientras dura `gtk_main()`.
        let state = unsafe { &*(user_data as *const WebViewLifecycleState) };
        if state.shutting_down.load(Ordering::SeqCst) {
            return;
        }

        let reason_label = match reason {
            0 => "crashed",
            1 => "exceeded-memory-limit",
            2 => "terminated-by-api",
            _ => "unknown",
        };
        tracing::warn!(
            "WebKitWebProcess terminó inesperadamente (razón: {reason_label}, código={reason})"
        );

        if reason == 2 {
            return;
        }

        let attempt = state.reload_attempts.fetch_add(1, Ordering::SeqCst);
        if attempt < MAX_WEB_PROCESS_RELOADS {
            tracing::info!(
                "Reintentando carga automática de Corvus ADE en WebView ({}/{})",
                attempt + 1,
                MAX_WEB_PROCESS_RELOADS
            );
            // SAFETY: `webview` y `state.url_cstr` son punteros válidos en el hilo principal GTK.
            unsafe {
                (state.load_uri)(webview, state.url_cstr.as_ptr());
            }
        } else if let Some(load_html) = state.load_html {
            tracing::error!(
                "WebKitWebProcess agotó los reintentos automáticos ({MAX_WEB_PROCESS_RELOADS})"
            );
            // SAFETY: `webview`, `recovery_html_cstr` y `url_cstr` permanecen vivos hasta cerrar `gtk_main()`.
            unsafe {
                load_html(
                    webview,
                    state.recovery_html_cstr.as_ptr(),
                    state.url_cstr.as_ptr(),
                );
            }
        }
    }

    unsafe extern "C" fn on_window_destroy(_window: *mut c_void, user_data: *mut c_void) {
        if !user_data.is_null() {
            // SAFETY: `user_data` apunta al `WebViewLifecycleState` activo durante la vida de la ventana GTK.
            let state = unsafe { &*(user_data as *const WebViewLifecycleState) };
            state.shutting_down.store(true, Ordering::SeqCst);
            if let Some(stop_loading) = state.stop_loading
                && !state.webview.is_null()
            {
                // SAFETY: `state.webview` es un `WebKitWebView*` válido en teardown ordenado.
                unsafe {
                    stop_loading(state.webview);
                }
            }
            // SAFETY: Finaliza el bucle `gtk_main()` al destruirse la ventana principal.
            unsafe {
                (state.gtk_main_quit)();
            }
        }
    }

    #[allow(dead_code)]
    pub fn has_graphical_session() -> bool {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        has_display || has_wayland
    }

    /// Comprueba si el esquema GSettings que GTK3 consulta al arrancar contiene la clave
    /// `antialiasing`. En GNOME recientes esa clave se eliminó y GTK3 aborta con
    /// `GLib-GIO-ERROR` (SIGABRT) al leerla, por lo que la ventana WebView nativa no es viable.
    fn gtk_xsettings_schema_has_antialiasing() -> bool {
        use std::ffi::{CString, c_char, c_int, c_void};

        type FnSourceGetDefault = unsafe extern "C" fn() -> *mut c_void;
        type FnSourceLookup =
            unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> *mut c_void;
        type FnSchemaHasKey = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
        type FnSchemaUnref = unsafe extern "C" fn(*mut c_void);

        let Ok(lib_name) = CString::new("libgio-2.0.so.0") else {
            return true;
        };
        // SAFETY: `lib_name` es una cadena C terminada en NUL y válida.
        let handle = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return true;
        }

        // SAFETY: se resuelven símbolos de libgio, se comprueba cada puntero antes de usarlo y
        // `schema` se libera con `g_settings_schema_unref` cuando está disponible.
        unsafe {
            let sym = |name: &std::ffi::CStr| libc::dlsym(handle, name.as_ptr());
            let get_default_ptr = sym(c"g_settings_schema_source_get_default");
            let lookup_ptr = sym(c"g_settings_schema_source_lookup");
            let has_key_ptr = sym(c"g_settings_schema_has_key");
            let unref_ptr = sym(c"g_settings_schema_unref");
            if get_default_ptr.is_null() || lookup_ptr.is_null() || has_key_ptr.is_null() {
                return true;
            }
            let get_default: FnSourceGetDefault = std::mem::transmute_copy(&get_default_ptr);
            let lookup: FnSourceLookup = std::mem::transmute_copy(&lookup_ptr);
            let has_key: FnSchemaHasKey = std::mem::transmute_copy(&has_key_ptr);
            let unref: Option<FnSchemaUnref> = if unref_ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute_copy(&unref_ptr))
            };

            let source = get_default();
            if source.is_null() {
                return true;
            }
            let Ok(schema_id) = CString::new("org.gnome.settings-daemon.plugins.xsettings") else {
                return true;
            };
            let Ok(key) = CString::new("antialiasing") else {
                return true;
            };
            let schema = lookup(source, schema_id.as_ptr(), 1);
            if schema.is_null() {
                return true;
            }
            let present = has_key(schema, key.as_ptr()) != 0;
            if let Some(unref) = unref {
                unref(schema);
            }
            present
        }
    }

    pub fn is_native_webview_available() -> bool {
        if std::env::var("CORVUS_DISABLE_GTK_WEBVIEW").as_deref() == Ok("1") {
            tracing::info!("WebView GTK desactivada por CORVUS_DISABLE_GTK_WEBVIEW=1");
            return false;
        }
        if !has_graphical_session() {
            return false;
        }
        if !gtk_xsettings_schema_has_antialiasing() {
            tracing::warn!(
                "Esquema GSettings sin la clave 'antialiasing'; se usará el navegador en lugar de GTK/WebKit"
            );
            return false;
        }
        WebKitApi::cached().is_ok()
    }

    #[cfg(test)]
    #[test]
    fn xsettings_schema_probe_returns_bool_without_panicking() {
        let _ = gtk_xsettings_schema_has_antialiasing();
    }

    #[cfg(test)]
    pub fn probe_api_symbols() -> Result<()> {
        let _api = WebKitApi::cached()?;
        Ok(())
    }

    pub fn run_native_webview_window(cfg: NativeWindowConfig) -> Result<()> {
        if !has_graphical_session() {
            bail!("No hay sesión gráfica (DISPLAY/WAYLAND_DISPLAY) para abrir ventana nativa.");
        }

        let api = WebKitApi::cached()?;

        let c_prg = CString::new("corvus-ade")?;
        let c_app_name = CString::new("Corvus ADE")?;
        let c_title = CString::new(cfg.title)?;
        let c_url = CString::new(cfg.url.as_str())?;
        let c_sig_destroy = CString::new("destroy")?;
        let c_sig_perm = CString::new("permission-request")?;
        let c_sig_terminated = CString::new("web-process-terminated")?;
        let c_sig_load_changed = CString::new("load-changed")?;
        let c_sig_decide_policy = CString::new("decide-policy")?;
        let c_ua_name = CString::new("CorvusADE")?;
        let c_ua_version = CString::new(env!("CARGO_PKG_VERSION"))?;
        let allowed_origin = extract_loopback_origin(&cfg.url);
        let recovery_html = build_recovery_html(&cfg.url);
        let recovery_html_cstr = CString::new(recovery_html)?;

        let mut tmp_icon_file = tempfile::Builder::new()
            .prefix("corvus-ade-icon-")
            .suffix(".png")
            .tempfile()
            .context("No se pudo crear el archivo temporal seguro para el icono")?;
        if !cfg.icon_png.is_empty() {
            tmp_icon_file
                .write_all(cfg.icon_png)
                .context("No se pudo escribir el icono PNG temporal")?;
        } else {
            tmp_icon_file
                .write_all(cfg.icon_svg.as_bytes())
                .context("No se pudo escribir el icono SVG temporal")?;
        }
        tmp_icon_file
            .flush()
            .context("No se pudo sincronizar el icono temporal")?;
        let c_icon_path = CString::new(tmp_icon_file.path().to_string_lossy().as_bytes())?;
        let c_icon_name = CString::new("corvus-ade")?;

        // SAFETY: todas las cadenas C y el estado alojado con `LifecyclePtrGuard` viven durante todo `gtk_main()`
        // y todos los punteros GTK/WebKit se validan antes de usarse.
        unsafe {
            (api.g_set_prgname)(c_prg.as_ptr());
            (api.g_set_application_name)(c_app_name.as_ptr());

            if (api.gtk_init_check)(ptr::null_mut(), ptr::null_mut()) == 0 {
                bail!("gtk_init_check falló al inicializar el servidor gráfico");
            }
            if let (Some(get_settings), Some(g_set)) =
                (api.gtk_settings_get_default, api.g_object_set)
            {
                let gtk_settings = get_settings();
                if !gtk_settings.is_null() {
                    g_set(
                        gtk_settings,
                        c"gtk-application-prefer-dark-theme".as_ptr(),
                        1 as c_int,
                        ptr::null::<c_void>(),
                    );
                }
            }

            let window = (api.gtk_window_new)(0); // GTK_WINDOW_TOPLEVEL
            if window.is_null() {
                bail!("gtk_window_new devolvió puntero nulo");
            }
            (api.gtk_window_set_title)(window, c_title.as_ptr());
            (api.gtk_window_set_default_size)(window, cfg.width.max(640), cfg.height.max(480));
            if let Some(set_icon_name) = api.gtk_window_set_icon_name {
                set_icon_name(window, c_icon_name.as_ptr());
            }
            let _ =
                (api.gtk_window_set_icon_from_file)(window, c_icon_path.as_ptr(), ptr::null_mut());

            let webview = (api.webkit_web_view_new)();
            if webview.is_null() {
                bail!("webkit_web_view_new devolvió puntero nulo");
            }

            let settings = (api.webkit_web_view_get_settings)(webview);
            if !settings.is_null() {
                (api.webkit_settings_set_enable_javascript)(settings, 1);
                (api.webkit_settings_set_enable_developer_extras)(settings, 1);
                if let Some(set_media) = api.webkit_settings_set_enable_media_stream {
                    set_media(settings, 1);
                }
                if let Some(set_audio) = api.webkit_settings_set_enable_webaudio {
                    set_audio(settings, 1);
                }
                let force_gpu = std::env::var("CORVUS_WEBKIT_GPU").ok();
                let force_dmabuf = std::env::var("WEBKIT_FORCE_DMABUF_RENDERER").ok();
                if should_disable_hw_accel_from(force_gpu.as_deref(), force_dmabuf.as_deref())
                    && let Some(set_hw_accel) = api.webkit_settings_set_hardware_acceleration_policy
                {
                    set_hw_accel(settings, WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER);
                }
                if let Some(set_ua) = api.webkit_settings_set_user_agent_with_application_details {
                    set_ua(settings, c_ua_name.as_ptr(), c_ua_version.as_ptr());
                }
            }

            if let Some(set_bg) = api.webkit_web_view_set_background_color {
                let dark_bg = GdkRgba {
                    red: 0.090,
                    green: 0.071,
                    blue: 0.059,
                    alpha: 1.0,
                };
                set_bg(webview, &dark_bg);
            }

            let lifecycle_ptr = Box::into_raw(Box::new(WebViewLifecycleState {
                url_cstr: c_url.clone(),
                allowed_origin,
                recovery_html_cstr,
                load_uri: api.webkit_web_view_load_uri,
                web_view_get_uri: api.webkit_web_view_get_uri,
                load_html: api.webkit_web_view_load_html,
                stop_loading: api.webkit_web_view_stop_loading,
                permission_allow: api.webkit_permission_request_allow,
                permission_deny: api.webkit_permission_request_deny,
                user_media_is_for_audio: api.webkit_user_media_permission_is_for_audio_device,
                user_media_is_for_video: api.webkit_user_media_permission_is_for_video_device,
                navigation_action_get_request: api.webkit_navigation_action_get_request,
                uri_request_get_uri: api.webkit_uri_request_get_uri,
                policy_decision_use: api.webkit_policy_decision_use,
                policy_decision_ignore: api.webkit_policy_decision_ignore,
                g_type_name_from_instance: api.g_type_name_from_instance,
                gtk_main_quit: api.gtk_main_quit,
                webview,
                reload_attempts: AtomicUsize::new(0),
                shutting_down: AtomicBool::new(false),
            }));
            let _lifecycle_guard = LifecyclePtrGuard(lifecycle_ptr);

            (api.g_signal_connect_data)(
                webview,
                c_sig_perm.as_ptr(),
                on_permission_request as *const c_void,
                lifecycle_ptr.cast::<c_void>(),
                ptr::null(),
                0,
            );

            (api.g_signal_connect_data)(
                webview,
                c_sig_terminated.as_ptr(),
                on_web_process_terminated as *const c_void,
                lifecycle_ptr.cast::<c_void>(),
                ptr::null(),
                0,
            );

            (api.g_signal_connect_data)(
                webview,
                c_sig_load_changed.as_ptr(),
                on_load_changed as *const c_void,
                lifecycle_ptr.cast::<c_void>(),
                ptr::null(),
                0,
            );

            (api.g_signal_connect_data)(
                webview,
                c_sig_decide_policy.as_ptr(),
                on_decide_policy as *const c_void,
                lifecycle_ptr.cast::<c_void>(),
                ptr::null(),
                0,
            );

            (api.g_signal_connect_data)(
                window,
                c_sig_destroy.as_ptr(),
                on_window_destroy as *const c_void,
                lifecycle_ptr.cast::<c_void>(),
                ptr::null(),
                0,
            );

            (api.webkit_web_view_load_uri)(webview, c_url.as_ptr());
            (api.gtk_container_add)(window, webview);
            (api.gtk_widget_show_all)(window);

            // Evita advertencia de tipos c_uchar en FFI
            let _: c_uchar = 0;
            (api.gtk_main)();
        }

        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod linux {
    use anyhow::{Result, bail};

    use super::NativeWindowConfig;

    pub fn is_native_webview_available() -> bool {
        false
    }

    #[cfg(test)]
    pub fn probe_api_symbols() -> Result<()> {
        bail!("WebView GTK3/WebKit2GTK solo soportado en Linux")
    }

    pub fn run_native_webview_window(_cfg: NativeWindowConfig) -> Result<()> {
        bail!("La ventana WebView GTK3 solo está disponible en Linux")
    }
}

/// Indica si el sistema dispone de sesión gráfica y librerías runtime GTK3 + WebKit2GTK 4.1.
#[must_use]
pub fn is_native_webview_available() -> bool {
    linux::is_native_webview_available()
}

/// Abre la interfaz de Corvus dentro de una ventana de aplicación ejecutable nativa sin abrir navegador externo.
pub fn run_native_webview_window(cfg: NativeWindowConfig) -> anyhow::Result<()> {
    linux::run_native_webview_window(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_renderer_policy_respects_explicit_overrides() {
        assert!(should_disable_dmabuf_renderer_from(None, None));
        assert!(should_disable_dmabuf_renderer_from(None, Some("0")));
        assert!(!should_disable_dmabuf_renderer_from(Some("0"), None));
        assert!(!should_disable_dmabuf_renderer_from(Some("1"), None));
        assert!(!should_disable_dmabuf_renderer_from(None, Some("1")));
    }

    #[test]
    fn hw_accel_policy_respects_gpu_and_dmabuf_opt_in() {
        assert!(should_disable_hw_accel_from(None, None));
        assert!(should_disable_hw_accel_from(Some("0"), Some("0")));
        assert!(!should_disable_hw_accel_from(Some("1"), None));
        assert!(!should_disable_hw_accel_from(None, Some("1")));
    }

    #[test]
    fn recovery_html_escapes_special_characters_and_matches_dark_theme() {
        let html = build_recovery_html("http://127.0.0.1:7878/?a=1&b=<script>\"");
        assert!(html.contains("#17120f"));
        assert!(html.contains("#d97248"));
        assert!(html.contains("corvus desktop --web"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("&amp;b=&lt;script&gt;&quot;"));
    }

    #[test]
    fn native_webview_symbol_resolution_probe_does_not_panic() {
        let first = linux::probe_api_symbols();
        let second = linux::probe_api_symbols();
        // En máquinas con `libgtk-3.so.0` + `libwebkit2gtk-4.1.so.0` debe resolver todos los símbolos sin error;
        // en entornos sin GUI simplemente devuelve `Err` sin hacer panic.
        if std::path::Path::new("/usr/lib/x86_64-linux-gnu/libwebkit2gtk-4.1.so.0").exists()
            && std::path::Path::new("/usr/lib/x86_64-linux-gnu/libgtk-3.so.0").exists()
        {
            assert!(
                first.is_ok(),
                "los símbolos GTK3/WebKit2GTK deben resolverse: {first:?}"
            );
            assert!(
                second.is_ok(),
                "la caché OnceLock debe reutilizar los símbolos GTK3/WebKit2GTK sin error: {second:?}"
            );
        }
    }

    #[test]
    fn permission_request_allows_only_user_media_on_active_loopback_origin() {
        let origin = extract_loopback_origin("http://127.0.0.1:41234/?token=secret");
        assert_eq!(origin.as_deref(), Some("http://127.0.0.1:41234/"));
        assert_eq!(extract_loopback_origin("https://127.0.0.1:41234/"), None);
        assert_eq!(extract_loopback_origin("http://localhost:41234/"), None);

        assert!(should_allow_permission_request(
            Some("http://127.0.0.1:41234/?token=secret"),
            origin.as_deref(),
            Some("WebKitUserMediaPermissionRequest"),
        ));
        assert!(should_allow_permission_request(
            Some("http://127.0.0.1:41234/"),
            origin.as_deref(),
            Some("WebKitUserMediaPermissionRequest"),
        ));

        for bad_type in [
            None,
            Some("WebKitGeolocationPermissionRequest"),
            Some("WebKitNotificationPermissionRequest"),
            Some("WebKitPointerLockPermissionRequest"),
        ] {
            assert!(!should_allow_permission_request(
                Some("http://127.0.0.1:41234/"),
                origin.as_deref(),
                bad_type,
            ));
        }

        for bad_uri in [
            None,
            Some("about:blank"),
            Some("file:///etc/passwd"),
            Some("http://127.0.0.1:9999/"),
            Some("https://127.0.0.1:41234/"),
            Some("http://127.0.0.1:41234@evil.example/"),
            Some("https://evil.example/"),
        ] {
            assert!(!should_allow_permission_request(
                bad_uri,
                origin.as_deref(),
                Some("WebKitUserMediaPermissionRequest"),
            ));
        }
    }
}
