use crate::{KeyringAdapter, KeyringImpl};
use jni::objects::{JByteArray, JObject, JValue};
use sha2::{Digest, Sha256};

fn access(
    service: &str,
    user: &str,
    value: Option<&str>,
    delete: bool,
) -> Result<Option<String>, String> {
    let unavailable = |_| "Android Keystore unavailable".to_string();
    let context = ndk_context::android_context();
    // android-activity 0.6 stores a process-wide Application global ref.
    let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) }.map_err(unavailable)?;
    let mut env = vm.attach_current_thread().map_err(unavailable)?;
    let application = unsafe { JObject::from_raw(context.context().cast()) };
    let result = env.with_local_frame(8, |env| -> jni::errors::Result<_> {
        let mut hash = Sha256::new();
        hash.update((service.len() as u64).to_be_bytes());
        hash.update(service);
        hash.update(user);
        let id = env.new_string(format!("{:x}", hash.finalize()))?;
        let bytes = match value {
            Some(s) => JObject::from(env.byte_array_from_slice(s.as_bytes())?),
            None => JObject::null(),
        };
        let reply = env
            .call_method(
                &application,
                "credential",
                "(Ljava/lang/String;[BZZ)[B",
                &[
                    JValue::Object(&id),
                    JValue::Object(&bytes),
                    JValue::Bool(delete.into()),
                    JValue::Bool((service == crate::account::VAULT_SERVICE &&
                        user == crate::account::VAULT_ENTRY).into()),
                ],
            )?
            .l()?;
        if reply.is_null() {
            return Ok(None);
        }
        Ok(Some(env.convert_byte_array(JByteArray::from(reply))?))
    });
    if result.is_err() {
        let _ = env.exception_clear();
    }
    result
        .map_err(unavailable)?
        .map(String::from_utf8)
        .transpose()
        .map_err(|_| "Invalid Android credential".into())
}

impl KeyringAdapter for KeyringImpl {
    fn set_password(&self, service: &str, user: &str, password: &str) -> Result<(), String> {
        access(service, user, Some(password), false).map(drop)
    }
    fn get_password(&self, service: &str, user: &str) -> Result<Option<String>, String> {
        access(service, user, None, false)
    }
    fn delete_password(&self, service: &str, user: &str) -> Result<(), String> {
        access(service, user, None, true).map(drop)
    }
}
