//! The Android ABI boundary. All application logic is safe Rust.
use android_activity::AndroidApp;
use jni::{
    JavaVM,
    objects::{GlobalRef, JString, JValue},
};
use std::sync::Arc;

pub struct Bridge {
    vm: JavaVM,
    activity: GlobalRef,
    // Keeps the AndroidApp and its VM/activity references alive across worker calls.
    _app: AndroidApp,
}

impl Bridge {
    pub fn new(app: AndroidApp) -> Result<Arc<Self>, String> {
        let (vm, activity) = lightcraft_sysmem::android::activity_refs(&app).map_err(|e| e.to_string())?;
        Ok(Arc::new(Self { vm, activity, _app: app }))
    }

    /// Java always returns a JSON envelope; exceptions are translated and cleared.
    pub fn call(&self, request: serde_json::Value) -> Result<serde_json::Value, String> {
        let mut env = self.vm.attach_current_thread().map_err(|e| e.to_string())?;
        // A render thread can already be permanently attached. A scoped JNI local
        // frame avoids accumulating two references on every event-poll frame.
        let text = env
            .with_local_frame(8, |env| -> jni::errors::Result<String> {
                let arg = env.new_string(request.to_string())?;
                let object =
                    env.call_method(self.activity.as_obj(), "bridge", "(Ljava/lang/String;)Ljava/lang/String;", &[JValue::Object(&arg)])?.l()?;
                let result = JString::from(object);
                Ok(env.get_string(&result)?.into())
            })
            .map_err(|e| {
                let _ = env.exception_clear();
                format!("Android bridge: {e}")
            })?;
        let reply: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if let Some(error) = reply.get("error").and_then(|v| v.as_str()) {
            return Err(error.into());
        }
        Ok(reply)
    }

    pub fn read(&self, uri: &str) -> Result<Vec<u8>, String> {
        super::storage::validate_uri(uri)?;
        // A document deleted behind the app's back can leave the provider's openInputStream
        // blocking on a dead pipe (the render worker then never finishes). Ask first: a missing
        // document is an immediate error, so the caller can use the destination copy instead.
        // Only a confirmed answer stops the read: a failed check (a provider hiccup, a dropped
        // bridge call) must not make a local original unreadable.
        if self.exists(uri).ok().flatten() == Some(false) {
            return Err(format!("{uri}: the file is gone"));
        }
        let reply = self.call(serde_json::json!({"op":"read", "uri":uri}))?;
        let path = reply.get("path").and_then(|v| v.as_str()).ok_or("Android returned no source file")?;
        let result = std::fs::read(path).map_err(|e| e.to_string());
        let _ = std::fs::remove_file(path);
        result
    }

    /// Whether a SAF document still exists. `None` means the check itself failed (the caller then
    /// tries the read instead of treating the document as gone).
    fn exists(&self, uri: &str) -> Result<Option<bool>, String> {
        let reply = self.call(serde_json::json!({"op":"exists", "uri":uri}))?;
        Ok(reply.get("exists").and_then(serde_json::Value::as_bool))
    }
}

lightcraft_sysmem::android_entry!(run_activity);

fn run_activity(app: AndroidApp) {
    let error_path = app.internal_data_path().map(|p| p.join("startup-error.txt"));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| super::app::run(app)));
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(_) => Some("Unexpected panic during Android startup or rendering".into()),
    };
    if let Some(error) = error {
        if let Some(path) = error_path {
            let _ = std::fs::write(path, &error);
        }
        log::error!("LightCraft startup failed: {error}");
    }
}
