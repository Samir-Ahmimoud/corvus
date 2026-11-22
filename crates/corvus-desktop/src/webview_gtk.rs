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
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::{CString, c_char, c_int, c_uchar, c_uint, c_ulong, c_void};
    use std::path::PathBuf;
    use std::ptr;

    use anyhow::{Context, Result, anyhow, bail};

    use super::NativeWindowConfig;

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
    type FnGtkContainerAdd = unsafe extern "C" fn(*mut c_void, *mut c_void);
    type FnGtkWidgetShowAll = unsafe extern "C" fn(*mut c_void);
    type FnGtkMain = unsafe extern "C" fn();
    type FnGtkMainQuit = unsafe extern "C" fn();

    type FnWebkitWebViewNew = unsafe extern "C" fn() -> *mut c_void;
    type FnWebkitWebViewLoadUri = unsafe extern "C" fn(*mut c_void, *const c_char);
    type FnWebkitWebViewGetSettings = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type FnWebkitSettingsBool = unsafe extern "C" fn(*mut c_void, c_int);
    type FnWebkitWebViewSetBackgroundColor = unsafe extern "C" fn(*mut c_void, *const GdkRgba);
    type FnWebkitPermissionRequestAllow = unsafe extern "C" fn(*mut c_void);

    struct LoadedLibs {
        handles: Vec<*mut c_void>,
    }

    impl Drop for LoadedLibs {
        fn drop(&mut self) {
            for handle in self.handles.drain(..).rev() {
                if !handle.is_null() {
                    // SAFETY: cada puntero en `handles` fue obtenido con `libc::dlopen` válido.
                    unsafe {
                        libc::dlclose(handle);
                    }
                }
            }
        }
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
                // SAFETY: `c_lib` es una cadena C terminada en NUL y se comprueba el resultado no nulo.
                let handle =
                    unsafe { libc::dlopen(c_lib.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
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
                    drop(Self { handles });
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
            // SAFETY: `handle` pertenece a `dlopen` abierto y `c_name` termina en NUL.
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
        gtk_container_add: FnGtkContainerAdd,
        gtk_widget_show_all: FnGtkWidgetShowAll,
        gtk_main: FnGtkMain,
        gtk_main_quit: *const c_void,
        webkit_web_view_new: FnWebkitWebViewNew,
        webkit_web_view_load_uri: FnWebkitWebViewLoadUri,
        webkit_web_view_get_settings: FnWebkitWebViewGetSettings,
        webkit_settings_set_enable_javascript: FnWebkitSettingsBool,
        webkit_settings_set_enable_developer_extras: FnWebkitSettingsBool,
        webkit_settings_set_enable_media_stream: Option<FnWebkitSettingsBool>,
        webkit_settings_set_enable_webaudio: Option<FnWebkitSettingsBool>,
        webkit_web_view_set_background_color: Option<FnWebkitWebViewSetBackgroundColor>,
        webkit_permission_request_allow: FnWebkitPermissionRequestAllow,
    }

    impl WebKitApi {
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
                let gtk_container_add: FnGtkContainerAdd = libs.sym(2, "gtk_container_add")?;
                let gtk_widget_show_all: FnGtkWidgetShowAll = libs.sym(2, "gtk_widget_show_all")?;
                let gtk_main: FnGtkMain = libs.sym(2, "gtk_main")?;
                let gtk_main_quit_fn: FnGtkMainQuit = libs.sym(2, "gtk_main_quit")?;
                let gtk_main_quit = gtk_main_quit_fn as *const c_void;

                let webkit_web_view_new: FnWebkitWebViewNew = libs.sym(3, "webkit_web_view_new")?;
                let webkit_web_view_load_uri: FnWebkitWebViewLoadUri =
                    libs.sym(3, "webkit_web_view_load_uri")?;
                let webkit_web_view_get_settings: FnWebkitWebViewGetSettings =
                    libs.sym(3, "webkit_web_view_get_settings")?;
                let webkit_settings_set_enable_javascript: FnWebkitSettingsBool =
                    libs.sym(3, "webkit_settings_set_enable_javascript")?;
                let webkit_settings_set_enable_developer_extras: FnWebkitSettingsBool =
                    libs.sym(3, "webkit_settings_set_enable_developer_extras")?;
                let webkit_settings_set_enable_media_stream: Option<FnWebkitSettingsBool> =
                    libs.sym(3, "webkit_settings_set_enable_media_stream").ok();
                let webkit_settings_set_enable_webaudio: Option<FnWebkitSettingsBool> =
                    libs.sym(3, "webkit_settings_set_enable_webaudio").ok();
                let webkit_web_view_set_background_color: Option<
                    FnWebkitWebViewSetBackgroundColor,
                > = libs.sym(3, "webkit_web_view_set_background_color").ok();
                let webkit_permission_request_allow: FnWebkitPermissionRequestAllow =
                    libs.sym(3, "webkit_permission_request_allow")?;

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
                    gtk_container_add,
                    gtk_widget_show_all,
                    gtk_main,
                    gtk_main_quit,
                    webkit_web_view_new,
                    webkit_web_view_load_uri,
                    webkit_web_view_get_settings,
                    webkit_settings_set_enable_javascript,
                    webkit_settings_set_enable_developer_extras,
                    webkit_settings_set_enable_media_stream,
                    webkit_settings_set_enable_webaudio,
                    webkit_web_view_set_background_color,
                    webkit_permission_request_allow,
                })
            }
        }
    }

    struct TempIconGuard(PathBuf);

    impl Drop for TempIconGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    unsafe extern "C" fn on_permission_request(
        _webview: *mut c_void,
        request: *mut c_void,
        user_data: *mut c_void,
    ) -> c_int {
        if !request.is_null() && !user_data.is_null() {
            // SAFETY: `user_data` almacena el puntero a `webkit_permission_request_allow` mientras vive `GtkWindow`.
            let allow_fn: FnWebkitPermissionRequestAllow =
                unsafe { std::mem::transmute_copy(&user_data) };
            // SAFETY: `request` es un `WebKitPermissionRequest*` válido de la app local loopback.
            unsafe {
                allow_fn(request);
            }
            return 1;
        }
        0
    }

    #[allow(dead_code)]
    pub fn has_graphical_session() -> bool {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        has_display || has_wayland
    }

    pub fn is_native_webview_available() -> bool {
        has_graphical_session() && WebKitApi::load().is_ok()
    }

    #[cfg(test)]
    pub fn probe_api_symbols() -> Result<()> {
        let _api = WebKitApi::load()?;
        Ok(())
    }

    pub fn run_native_webview_window(cfg: NativeWindowConfig) -> Result<()> {
        if !has_graphical_session() {
            bail!("No hay sesión gráfica (DISPLAY/WAYLAND_DISPLAY) para abrir ventana nativa.");
        }

        let api = WebKitApi::load()?;

        let c_prg = CString::new("corvus-ade")?;
        let c_app_name = CString::new("Corvus ADE")?;
        let c_title = CString::new(cfg.title)?;
        let c_url = CString::new(cfg.url)?;
        let c_sig_destroy = CString::new("destroy")?;
        let c_sig_perm = CString::new("permission-request")?;

        let tmp_icon_path =
            std::env::temp_dir().join(format!("corvus-ade-icon-{}.svg", std::process::id()));
        std::fs::write(&tmp_icon_path, cfg.icon_svg).with_context(|| {
            format!(
                "No se pudo escribir el icono temporal en {}",
                tmp_icon_path.display()
            )
        })?;
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&tmp_icon_path, std::fs::Permissions::from_mode(0o600));
        }
        let _icon_guard = TempIconGuard(tmp_icon_path.clone());
        let c_icon_path = CString::new(tmp_icon_path.to_string_lossy().as_bytes())?;

        // SAFETY: todas las cadenas C viven en este stack frame durante `gtk_main()` y todos los punteros GTK/WebKit se validan antes de usarse.
        unsafe {
            (api.g_set_prgname)(c_prg.as_ptr());
            (api.g_set_application_name)(c_app_name.as_ptr());

            if (api.gtk_init_check)(ptr::null_mut(), ptr::null_mut()) == 0 {
                bail!("gtk_init_check falló al inicializar el servidor gráfico");
            }

            let window = (api.gtk_window_new)(0); // GTK_WINDOW_TOPLEVEL
            if window.is_null() {
                bail!("gtk_window_new devolvió puntero nulo");
            }
            (api.gtk_window_set_title)(window, c_title.as_ptr());
            (api.gtk_window_set_default_size)(window, cfg.width.max(640), cfg.height.max(480));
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
            }

            if let Some(set_bg) = api.webkit_web_view_set_background_color {
                let dark_bg = GdkRgba {
                    red: 0.043,
                    green: 0.051,
                    blue: 0.071,
                    alpha: 1.0,
                };
                set_bg(webview, &dark_bg);
            }

            let allow_ptr = api.webkit_permission_request_allow as *mut c_void;
            (api.g_signal_connect_data)(
                webview,
                c_sig_perm.as_ptr(),
                on_permission_request as *const c_void,
                allow_ptr,
                ptr::null(),
                0,
            );

            (api.g_signal_connect_data)(
                window,
                c_sig_destroy.as_ptr(),
                api.gtk_main_quit,
                ptr::null_mut(),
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
    fn native_webview_symbol_resolution_probe_does_not_panic() {
        let probe = linux::probe_api_symbols();
        // En máquinas con `libgtk-3.so.0` + `libwebkit2gtk-4.1.so.0` debe resolver todos los símbolos sin error;
        // en entornos sin GUI simplemente devuelve `Err` sin hacer panic.
        if std::path::Path::new("/usr/lib/x86_64-linux-gnu/libwebkit2gtk-4.1.so.0").exists()
            && std::path::Path::new("/usr/lib/x86_64-linux-gnu/libgtk-3.so.0").exists()
        {
            assert!(
                probe.is_ok(),
                "los símbolos GTK3/WebKit2GTK deben resolverse: {probe:?}"
            );
        }
    }
}
