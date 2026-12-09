//! Handing a downloaded APK to Android's package installer.
//!
//! The update used to open the APK's URL in a browser, which meant leaving
//! the app, a download in the notification shade, and a tap to find it again.
//! Downloading inside the app is easy; launching the installer is not, and no
//! Tauri plugin covers it:
//!
//! - A `file://` URI is refused outright since Android 7 (FileUriExposed).
//! - A `content://` URI needs `FLAG_GRANT_READ_URI_PERMISSION`, or the
//!   installer cannot read what it is told to install. The opener plugin sets
//!   only `FLAG_ACTIVITY_NEW_TASK` and no MIME type, so it cannot be used.
//!
//! So this builds the Intent itself over JNI, through the FileProvider that
//! `scripts/inject-manifest.py` declares as `<package>.fileprovider` over the
//! `updates/` folder of the app's external files, which is where
//! DownloadManager puts the download.
//!
//! Two things about the thread this runs on. It is one Rust attached to the
//! JVM, and on such a thread `FindClass` searches only the system's classes,
//! so the app's own `FileProvider` has to be loaded through the activity's
//! class loader. And a Java exception must not be left pending: it once
//! killed the app. jni clears any it finds when the attachment closure
//! returns, but it would also replace our error, which names the step that
//! failed, so each one is cleared and described here first.
//!
//! Android still shows its own install prompt. That is not avoidable for a
//! sideloaded app and is not worth trying to avoid: the confirmation is the
//! user's, not ours.

use std::path::Path;

/// Run `f` on this thread attached to the JVM, with the activity in hand.
///
/// The outer Result is jni's own (attaching, or an exception jni had to
/// catch); the inner one is ours, naming the step that failed. A pending Java
/// exception is cleared and appended to that step's error.
#[cfg(target_os = "android")]
fn with_activity<T>(
    f: impl FnOnce(&mut jni::Env, &jni::objects::JObject) -> Result<T, String>,
) -> Result<T, String> {
    use jni::objects::JObject;

    let ctx = ndk_context::android_context();
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) };
    let attached = vm.attach_current_thread(|env| -> jni::errors::Result<Result<T, String>> {
        // ndk_context holds the activity for the app's lifetime; this only
        // borrows that reference, and JObject never deletes it.
        let activity = unsafe { JObject::from_raw(env, ctx.context().cast()) };
        let result = f(env, &activity);
        if env.exception_check() {
            let thrown = env.exception_occurred();
            env.exception_clear();
            let described = thrown.and_then(|t| describe(env, &t));
            if let (Err(step), Some(java)) = (&result, described) {
                return Ok(Err(format!("{step}: {java}")));
            }
        }
        Ok(result)
    });
    attached.unwrap_or_else(|e| Err(format!("JNI: {e}")))
}

#[cfg(target_os = "android")]
pub fn install_apk(path: &Path) -> Result<(), String> {
    with_activity(|env, activity| start_installer(env, activity, path))
}

#[cfg(target_os = "android")]
fn describe(env: &mut jni::Env, thrown: &jni::objects::JThrowable) -> Option<String> {
    use jni::{jni_sig, jni_str, objects::JString};

    let text = env.call_method(
        thrown,
        jni_str!("toString"),
        jni_sig!("()Ljava/lang/String;"),
        &[],
    );
    // toString can throw too; never leave that pending either.
    env.exception_clear();
    let text = env.cast_local::<JString>(text.ok()?.l().ok()?).ok()?;
    text.try_to_string(env).ok()
}

#[cfg(target_os = "android")]
fn start_installer(
    env: &mut jni::Env,
    activity: &jni::objects::JObject,
    path: &Path,
) -> Result<(), String> {
    use jni::{
        jni_sig, jni_str,
        objects::{JClass, JString, JValue},
    };

    let path_str = path.to_string_lossy().to_string();

    let jpath = env.new_string(&path_str).map_err(|e| e.to_string())?;
    let file = env
        .new_object(
            jni_str!("java/io/File"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&jpath)],
        )
        .map_err(|e| format!("File: {e}"))?;

    let package = env
        .call_method(
            activity,
            jni_str!("getPackageName"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )
        .and_then(|v| v.l())
        .and_then(|o| env.cast_local::<JString>(o))
        .and_then(|s| s.try_to_string(env))
        .map_err(|e| format!("getPackageName: {e}"))?;
    let authority = env
        .new_string(format!("{package}.fileprovider"))
        .map_err(|e| e.to_string())?;

    let loader = env
        .call_method(
            activity,
            jni_str!("getClassLoader"),
            jni_sig!("()Ljava/lang/ClassLoader;"),
            &[],
        )
        .and_then(|v| v.l())
        .map_err(|e| format!("getClassLoader: {e}"))?;
    let class_name = env
        .new_string("androidx.core.content.FileProvider")
        .map_err(|e| e.to_string())?;
    let provider = env
        .call_method(
            &loader,
            jni_str!("loadClass"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
            &[JValue::Object(&class_name)],
        )
        .and_then(|v| v.l())
        .and_then(|o| env.cast_local::<JClass>(o))
        .map_err(|e| format!("loading FileProvider: {e}"))?;

    let uri = env
        .call_static_method(
            &provider,
            jni_str!("getUriForFile"),
            jni_sig!(
                "(Landroid/content/Context;Ljava/lang/String;Ljava/io/File;)Landroid/net/Uri;"
            ),
            &[
                JValue::Object(activity),
                JValue::Object(&authority),
                JValue::Object(&file),
            ],
        )
        .and_then(|v| v.l())
        .map_err(|e| format!("getUriForFile ({path_str}): {e}"))?;

    let action = env
        .new_string("android.intent.action.VIEW")
        .map_err(|e| e.to_string())?;
    let intent = env
        .new_object(
            jni_str!("android/content/Intent"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&action)],
        )
        .map_err(|e| format!("Intent: {e}"))?;

    let mime = env
        .new_string("application/vnd.android.package-archive")
        .map_err(|e| e.to_string())?;
    env.call_method(
        &intent,
        jni_str!("setDataAndType"),
        jni_sig!("(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;"),
        &[JValue::Object(&uri), JValue::Object(&mime)],
    )
    .map_err(|e| format!("setDataAndType: {e}"))?;

    const FLAG_GRANT_READ_URI_PERMISSION: i32 = 0x0000_0001;
    const FLAG_ACTIVITY_NEW_TASK: i32 = 0x1000_0000;
    env.call_method(
        &intent,
        jni_str!("addFlags"),
        jni_sig!("(I)Landroid/content/Intent;"),
        &[JValue::Int(
            FLAG_GRANT_READ_URI_PERMISSION | FLAG_ACTIVITY_NEW_TASK,
        )],
    )
    .map_err(|e| format!("addFlags: {e}"))?;

    env.call_method(
        activity,
        jni_str!("startActivity"),
        jni_sig!("(Landroid/content/Intent;)V"),
        &[JValue::Object(&intent)],
    )
    .map_err(|e| format!("startActivity: {e}"))?;

    Ok(())
}

// --- downloading through the system ---------------------------------------
//
// The download used to stream through the app's own HTTP client, which only
// runs while the app does. Switch away and Android freezes a backgrounded app
// within seconds, the connection times out, and the download failed. Android's
// DownloadManager is a system service: it carries on while the app is in the
// background or frozen, survives network changes, and shows its own progress
// notification. The app only polls it for progress while it is running.
//
// DownloadManager runs in another process, so it cannot write into the app's
// private cache. It writes to the app's own external files folder instead,
// which needs no permission, and which the FileProvider also covers (see
// `scripts/inject-manifest.py`).

/// What DownloadManager says about a download.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub enum Progress {
    Running { done: u64, total: u64 },
    Done,
    Failed(String),
}

#[cfg(target_os = "android")]
const UPDATES_DIR: &str = "updates";

/// Hand `url` to DownloadManager, saving it as `name` in the updates folder.
/// Returns the download's id and where the file will be.
#[cfg(target_os = "android")]
pub fn enqueue(url: &str, name: &str, title: &str) -> Result<(i64, std::path::PathBuf), String> {
    use jni::{jni_sig, jni_str, objects::JObject, objects::JString, objects::JValue};

    with_activity(|env, activity| {
        let dir = env
            .call_method(
                activity,
                jni_str!("getExternalFilesDir"),
                jni_sig!("(Ljava/lang/String;)Ljava/io/File;"),
                &[JValue::Object(&JObject::null())],
            )
            .and_then(|v| v.l())
            .map_err(|e| format!("getExternalFilesDir: {e}"))?;
        if dir.is_null() {
            return Err("there is no external storage to download to".into());
        }
        let base = env
            .call_method(
                &dir,
                jni_str!("getAbsolutePath"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )
            .and_then(|v| v.l())
            .and_then(|o| env.cast_local::<JString>(o))
            .and_then(|s| s.try_to_string(env))
            .map_err(|e| format!("getAbsolutePath: {e}"))?;

        // Earlier downloads are of no further use. A file already at the
        // target name would also make DownloadManager pick another name.
        let folder = std::path::Path::new(&base).join(UPDATES_DIR);
        if let Ok(entries) = std::fs::read_dir(&folder) {
            for e in entries.flatten() {
                std::fs::remove_file(e.path()).ok();
            }
        }
        std::fs::create_dir_all(&folder)
            .map_err(|e| format!("creating {}: {e}", folder.display()))?;
        let path = folder.join(name);

        let manager = download_manager(env, activity)?;

        let jurl = env.new_string(url).map_err(|e| e.to_string())?;
        let uri = env
            .call_static_method(
                jni_str!("android/net/Uri"),
                jni_str!("parse"),
                jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"),
                &[JValue::Object(&jurl)],
            )
            .and_then(|v| v.l())
            .map_err(|e| format!("Uri.parse: {e}"))?;
        let request = env
            .new_object(
                jni_str!("android/app/DownloadManager$Request"),
                jni_sig!("(Landroid/net/Uri;)V"),
                &[JValue::Object(&uri)],
            )
            .map_err(|e| format!("DownloadManager.Request: {e}"))?;

        let jtitle = env.new_string(title).map_err(|e| e.to_string())?;
        env.call_method(
            &request,
            jni_str!("setTitle"),
            jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/DownloadManager$Request;"),
            &[JValue::Object(&jtitle)],
        )
        .map_err(|e| format!("setTitle: {e}"))?;
        let mime = env
            .new_string("application/vnd.android.package-archive")
            .map_err(|e| e.to_string())?;
        env.call_method(
            &request,
            jni_str!("setMimeType"),
            jni_sig!("(Ljava/lang/String;)Landroid/app/DownloadManager$Request;"),
            &[JValue::Object(&mime)],
        )
        .map_err(|e| format!("setMimeType: {e}"))?;
        // VISIBILITY_VISIBLE: a notification while it runs, none after.
        env.call_method(
            &request,
            jni_str!("setNotificationVisibility"),
            jni_sig!("(I)Landroid/app/DownloadManager$Request;"),
            &[JValue::Int(0)],
        )
        .map_err(|e| format!("setNotificationVisibility: {e}"))?;
        let sub = env
            .new_string(format!("{UPDATES_DIR}/{name}"))
            .map_err(|e| e.to_string())?;
        env.call_method(
            &request,
            jni_str!("setDestinationInExternalFilesDir"),
            jni_sig!(
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Landroid/app/DownloadManager$Request;"
            ),
            &[
                JValue::Object(activity),
                JValue::Object(&JObject::null()),
                JValue::Object(&sub),
            ],
        )
        .map_err(|e| format!("setDestinationInExternalFilesDir: {e}"))?;

        let id = env
            .call_method(
                &manager,
                jni_str!("enqueue"),
                jni_sig!("(Landroid/app/DownloadManager$Request;)J"),
                &[JValue::Object(&request)],
            )
            .and_then(|v| v.j())
            .map_err(|e| format!("enqueue: {e}"))?;
        Ok((id, path))
    })
}

#[cfg(target_os = "android")]
fn download_manager<'local>(
    env: &mut jni::Env<'local>,
    activity: &jni::objects::JObject,
) -> Result<jni::objects::JObject<'local>, String> {
    use jni::{jni_sig, jni_str, objects::JValue};

    let service = env.new_string("download").map_err(|e| e.to_string())?;
    let manager = env
        .call_method(
            activity,
            jni_str!("getSystemService"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
            &[JValue::Object(&service)],
        )
        .and_then(|v| v.l())
        .map_err(|e| format!("getSystemService(download): {e}"))?;
    if manager.is_null() {
        return Err("this phone has no download manager".into());
    }
    Ok(manager)
}

/// Ask DownloadManager how download `id` is going.
#[cfg(target_os = "android")]
pub fn poll(id: i64) -> Result<Progress, String> {
    use jni::{jni_sig, jni_str, objects::JValue};

    with_activity(|env, activity| {
        let manager = download_manager(env, activity)?;
        let ids = env.new_long_array(1).map_err(|e| e.to_string())?;
        ids.set_region(env, 0, &[id]).map_err(|e| e.to_string())?;
        let query = env
            .new_object(
                jni_str!("android/app/DownloadManager$Query"),
                jni_sig!("()V"),
                &[],
            )
            .map_err(|e| format!("DownloadManager.Query: {e}"))?;
        env.call_method(
            &query,
            jni_str!("setFilterById"),
            jni_sig!("([J)Landroid/app/DownloadManager$Query;"),
            &[JValue::Object(&ids)],
        )
        .map_err(|e| format!("setFilterById: {e}"))?;
        let cursor = env
            .call_method(
                &manager,
                jni_str!("query"),
                jni_sig!("(Landroid/app/DownloadManager$Query;)Landroid/database/Cursor;"),
                &[JValue::Object(&query)],
            )
            .and_then(|v| v.l())
            .map_err(|e| format!("query: {e}"))?;
        if cursor.is_null() {
            return Err("the download manager returned nothing".into());
        }

        let read = |env: &mut jni::Env, column: &str, long: bool| -> Result<i64, String> {
            let name = env.new_string(column).map_err(|e| e.to_string())?;
            let index = env
                .call_method(
                    &cursor,
                    jni_str!("getColumnIndex"),
                    jni_sig!("(Ljava/lang/String;)I"),
                    &[JValue::Object(&name)],
                )
                .and_then(|v| v.i())
                .map_err(|e| format!("getColumnIndex({column}): {e}"))?;
            if index < 0 {
                return Err(format!("no {column} column"));
            }
            if long {
                env.call_method(
                    &cursor,
                    jni_str!("getLong"),
                    jni_sig!("(I)J"),
                    &[JValue::Int(index)],
                )
                .and_then(|v| v.j())
            } else {
                env.call_method(
                    &cursor,
                    jni_str!("getInt"),
                    jni_sig!("(I)I"),
                    &[JValue::Int(index)],
                )
                .and_then(|v| v.i())
                .map(i64::from)
            }
            .map_err(|e| format!("reading {column}: {e}"))
        };

        let found = env
            .call_method(&cursor, jni_str!("moveToFirst"), jni_sig!("()Z"), &[])
            .and_then(|v| v.z())
            .map_err(|e| format!("moveToFirst: {e}"));
        let result = match found {
            Err(e) => Err(e),
            // Cancelled from the notification, or cleared by the system.
            Ok(false) => Ok(Progress::Failed("the download was cancelled".into())),
            Ok(true) => (|| {
                let status = read(env, "status", false)?;
                Ok(match status {
                    // STATUS_SUCCESSFUL
                    8 => Progress::Done,
                    // STATUS_FAILED
                    16 => {
                        let reason = read(env, "reason", false)?;
                        Progress::Failed(format!("the download failed (reason {reason})"))
                    }
                    // Pending, running, or paused waiting for a network:
                    // DownloadManager resumes those itself.
                    _ => Progress::Running {
                        done: read(env, "bytes_so_far", true)?.max(0) as u64,
                        total: read(env, "total_size", true)?.max(0) as u64,
                    },
                })
            })(),
        };
        let _ = env.call_method(&cursor, jni_str!("close"), jni_sig!("()V"), &[]);
        result
    })
}

/// Is the app in front of the user?
///
/// Android ignores an activity started from the background, so an installer
/// launched while the user is in another app would silently never appear.
#[cfg(target_os = "android")]
pub fn in_foreground() -> bool {
    use jni::{jni_sig, jni_str, objects::JValue};

    with_activity(|env, _| {
        let info = env
            .new_object(
                jni_str!("android/app/ActivityManager$RunningAppProcessInfo"),
                jni_sig!("()V"),
                &[],
            )
            .map_err(|e| format!("RunningAppProcessInfo: {e}"))?;
        env.call_static_method(
            jni_str!("android/app/ActivityManager"),
            jni_str!("getMyMemoryState"),
            jni_sig!("(Landroid/app/ActivityManager$RunningAppProcessInfo;)V"),
            &[JValue::Object(&info)],
        )
        .map_err(|e| format!("getMyMemoryState: {e}"))?;
        let importance = env
            .get_field(&info, jni_str!("importance"), jni_sig!("I"))
            .and_then(|v| v.i())
            .map_err(|e| format!("importance: {e}"))?;
        // IMPORTANCE_FOREGROUND
        Ok(importance <= 100)
    })
    // If the question cannot be asked, do not hold the install back forever.
    .unwrap_or(true)
}

#[cfg(not(target_os = "android"))]
pub fn enqueue(_url: &str, _name: &str, _title: &str) -> Result<(i64, std::path::PathBuf), String> {
    Err("installing an APK only applies on Android".into())
}

#[cfg(not(target_os = "android"))]
pub fn poll(_id: i64) -> Result<Progress, String> {
    Err("installing an APK only applies on Android".into())
}

#[cfg(not(target_os = "android"))]
pub fn in_foreground() -> bool {
    true
}

/// On desktop there is no package installer.
#[cfg(not(target_os = "android"))]
pub fn install_apk(path: &Path) -> Result<(), String> {
    let _ = path;
    Err("installing an APK only applies on Android".into())
}
