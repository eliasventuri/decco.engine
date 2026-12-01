use decco_core::{config::EngineConfig, DeccoEngine};
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jstring, JNI_TRUE};
use jni::JNIEnv;
use once_cell::sync::OnceCell;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::OnceLock;
use tokio::runtime::Runtime;
use tracing::info;

struct AndroidEngineRuntime {
    rt: Runtime,
    engine: Mutex<Option<DeccoEngine>>,
}

static ANDROID_RUNTIME: OnceCell<AndroidEngineRuntime> = OnceCell::new();
static AUTH_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn auth_token() -> &'static Mutex<Option<String>> {
    AUTH_TOKEN.get_or_init(|| Mutex::new(None))
}

fn get_runtime() -> &'static AndroidEngineRuntime {
    ANDROID_RUNTIME.get_or_init(|| {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .try_init();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to initialize Tokio runtime for Android");

        AndroidEngineRuntime {
            rt,
            engine: Mutex::new(None),
        }
    })
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.startEngine(baseDir: String, port: Int, isTvMode: Boolean, downloadsDir: String): Int`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_startEngine<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    base_dir: JString<'local>,
    port: jint,
    is_tv_mode: jboolean,
    downloads_dir: JString<'local>,
) -> jint {
    let base_dir_str: String = match env.get_string(&base_dir) {
        Ok(s) => s.into(),
        Err(_) => return -1,
    };
    let downloads_dir_str: String = match env.get_string(&downloads_dir) {
        Ok(s) => s.into(),
        Err(_) => return -1,
    };

    let tv_mode = is_tv_mode == JNI_TRUE;
    let runtime = get_runtime();

    {
        let existing = runtime.engine.lock();
        if let Some(ref eng) = *existing {
            let p = *eng.state.torrent_mgr.primary_port.read();
            return p as jint;
        }
    }

    let mut config = EngineConfig::new(PathBuf::from(base_dir_str), tv_mode);
    if !downloads_dir_str.trim().is_empty() {
        let downloads_dir = PathBuf::from(downloads_dir_str);
        if std::fs::create_dir_all(&downloads_dir).is_err() {
            return -1;
        }
        // Keep metadata in app-private storage while placing completed files on removable storage.
        config.completed_downloads_dir = downloads_dir;
    }
    if port > 0 {
        config.ports = vec![port as u16, 18889, 18888];
    }

    let token = auth_token().lock().clone();
    let engine = token
        .map(|value| DeccoEngine::new_with_auth(config.clone(), value))
        .unwrap_or_else(|| DeccoEngine::new(config));
    let engine_clone = engine.clone();

    let bound_port = runtime.rt.block_on(async move {
        match engine_clone.start().await {
            Ok(ports) => ports.first().copied().unwrap_or(8888) as jint,
            Err(_) => -1,
        }
    });

    if bound_port > 0 {
        info!(
            "[Android-JNI] Decco Rust Engine started on port {} (tvMode={})",
            bound_port, tv_mode
        );
        *runtime.engine.lock() = Some(engine);
    }

    bound_port
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.configureAuthToken(token: String)`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_configureAuthToken<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    token: JString<'local>,
) {
    let Ok(token) = env.get_string(&token) else {
        return;
    };
    *auth_token().lock() = Some(token.into());
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.setMeteredMode(isMetered: Boolean)`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_setMeteredMode<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
    is_metered: jboolean,
) {
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    if let Some(ref engine) = *guard {
        engine
            .state
            .torrent_mgr
            .set_metered_mode(is_metered == JNI_TRUE);
    }
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.prewarmTorrent(hash: String)`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_prewarmTorrent<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    hash: JString<'local>,
) {
    let Ok(hash_str) = env.get_string(&hash) else {
        return;
    };
    let clean_hash: String = String::from(hash_str).trim().to_ascii_lowercase();
    if clean_hash.is_empty() {
        return;
    }
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    if let Some(ref engine) = *guard {
        let mgr = engine.state.torrent_mgr.clone();
        let dl_mgr = engine.state.downloads_mgr.clone();
        mgr.cancel_stop_grace_timeout(&clean_hash);
        runtime.rt.spawn(async move {
            let _ = decco_core::torrent::prefetch_torrent_cache_file(
                &clean_hash,
                &mgr.config.streaming_cache_dir,
            )
            .await;

            let another_stream_active = mgr
                .active_streaming_hash
                .read()
                .as_deref()
                .map(|h| h != clean_hash.as_str())
                .unwrap_or(false);

            if !another_stream_active && !mgr.active_engines.read().contains_key(&clean_hash) {
                mgr.start_or_get_engine(&clean_hash, None, None, None, None)
                    .await;

                // Auto-cleanup after 25s if the user never actually starts playback
                let mgr_cleanup = std::sync::Arc::clone(&mgr);
                let hash_cleanup = clean_hash.clone();
                let timer = tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(25)).await;
                    let is_shared = dl_mgr
                        .active_downloads
                        .read()
                        .values()
                        .any(|dl| dl.meta.hash == hash_cleanup);
                    if !is_shared {
                        mgr_cleanup.destroy_engine(&hash_cleanup);
                        let mut active_stream = mgr_cleanup.active_streaming_hash.write();
                        if active_stream.as_deref() == Some(hash_cleanup.as_str()) {
                            *active_stream = None;
                        }
                        info!(
                            "[Android-JNI] Cleaned up unused prewarmed torrent {}",
                            hash_cleanup
                        );
                    }
                });
                mgr.stop_grace_timers.write().insert(clean_hash, timer);
            }
        });
    }
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.clearCache(): Boolean`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_clearCache<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jboolean {
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    if let Some(ref engine) = *guard {
        if engine.clear_cache().is_ok() {
            return JNI_TRUE;
        }
    }
    0
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.hasActiveDownloads(): Boolean`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_hasActiveDownloads<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jboolean {
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    if let Some(ref engine) = *guard {
        if engine.state.downloads_mgr.has_pending_downloads() {
            return JNI_TRUE;
        }
    }
    0
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.getActiveHashesJson(): String`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_getActiveHashesJson<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    let json_str = guard
        .as_ref()
        .and_then(|engine| {
            let mut hashes: Vec<String> =
                engine.state.active_torrent_hashes().into_iter().collect();
            hashes.sort();
            serde_json::to_string(&hashes).ok()
        })
        .unwrap_or_else(|| "[]".to_string());

    env.new_string(json_str)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.pauseAllTorrents()`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_pauseAllTorrents<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) {
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    if let Some(ref engine) = *guard {
        engine.state.torrent_mgr.destroy_all_engines();
        engine.state.downloads_mgr.pause_all_downloads();
    }
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.shutdown()`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_shutdown<'local>(
    _env: JNIEnv<'local>,
    _class: JClass<'local>,
) {
    let runtime = get_runtime();
    let mut guard = runtime.engine.lock();
    if let Some(engine) = guard.take() {
        engine.shutdown();
        info!("[Android-JNI] Rust Engine state shut down");
    }
}

/// JNI Entrypoint: `com.decco.core.engine.RustEngineBridge.getDownloadsPayloadJson(): String`
#[no_mangle]
pub extern "system" fn Java_com_decco_core_engine_RustEngineBridge_getDownloadsPayloadJson<
    'local,
>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let runtime = get_runtime();
    let guard = runtime.engine.lock();
    let json_str = if let Some(ref engine) = *guard {
        serde_json::to_string(&engine.state.downloads_mgr.get_downloads_payload())
            .unwrap_or_else(|_| "{\"downloads\":[]}".to_string())
    } else {
        "{\"downloads\":[]}".to_string()
    };

    env.new_string(json_str)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}
