/// Read the Android Material You / dynamic system accent RGB tuple, if available.
#[allow(dead_code)]
pub(crate) fn system_accent_rgb() -> Option<(u8, u8, u8)> {
    #[cfg(target_os = "android")]
    {
        jni::jni_system_accent_rgb()
    }
    #[cfg(not(target_os = "android"))]
    {
        None
    }
}

/// Synchronize Android system status/navigation bar light/dark icon appearance.
#[allow(dead_code)]
pub(crate) fn set_system_bar_appearance(dark: bool) {
    #[cfg(target_os = "android")]
    {
        jni::jni_set_system_bar_appearance(dark);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = dark;
    }
}

/// Open a URL in the Android system browser via Intent.ACTION_VIEW.
#[allow(dead_code)]
pub(crate) fn open_browser_url(url: &str) -> bool {
    #[cfg(target_os = "android")]
    {
        jni::jni_open_browser_url(url)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = url;
        false
    }
}

#[cfg(any(target_os = "android", test))]
#[cfg_attr(not(any(test, feature = "host-runtime")), allow(dead_code))]
pub(crate) mod downloads;

#[cfg(target_os = "android")]
mod jni;
#[cfg(target_os = "android")]
pub(crate) use jni::*;

#[cfg(all(any(target_os = "android", test), any(test, feature = "host-runtime")))]
mod lease;

#[cfg(all(any(target_os = "android", test), any(test, feature = "host-runtime")))]
pub(crate) use lease::AndroidHostSnapshot;

#[cfg(any(target_os = "android", test))]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum AndroidHostState {
    Running,
    Starting,
    Stopping,
    #[default]
    Stopped,
    Failed(String),
}

#[cfg(any(target_os = "android", test))]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) mod notifications;

#[cfg(target_os = "android")]
mod notification_jni {
    use super::{jni_boundary, notifications, nullable_string};
    use miocube_types::notifications::NotificationCounter;
    use nsh::jni::{
        JNIEnv,
        objects::{JClass, JString},
        sys::{JNI_FALSE, jboolean, jint, jlong},
    };

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeNotificationInit(
        mut env: JNIEnv,
        class: JClass,
    ) {
        jni_boundary(&mut env, (), |env| notifications::java::init(env, class));
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeNotificationSession(
        mut env: JNIEnv,
        _: JClass,
        lease: jlong,
        flags: jint,
    ) -> jlong {
        jni_boundary(&mut env, 0, |_| {
            #[cfg(feature = "host-runtime")]
            return Ok(notifications::bind(lease as u64, flags));
            #[cfg(not(feature = "host-runtime"))]
            Ok(0)
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeNotificationCurrent(
        mut env: JNIEnv,
        _: JClass,
        lease: jlong,
        session: jlong,
        capture: jboolean,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |_| {
            #[cfg(feature = "host-runtime")]
            return Ok(notifications::current(
                lease as u64,
                NotificationCounter(session as u64),
                capture != JNI_FALSE,
            ) as jboolean);
            #[cfg(not(feature = "host-runtime"))]
            Ok(JNI_FALSE)
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeNotificationEvent(
        mut env: JNIEnv,
        _: JClass,
        lease: jlong,
        event: JString,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            #[cfg(feature = "host-runtime")]
            return Ok(nullable_string(env, &event)?
                .is_some_and(|raw| notifications::event(lease as u64, &raw))
                as jboolean);
            #[cfg(not(feature = "host-runtime"))]
            Ok(JNI_FALSE)
        })
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeNotificationDetach(
        mut env: JNIEnv,
        _: JClass,
        lease: jlong,
    ) {
        jni_boundary(&mut env, (), |_| {
            #[cfg(feature = "host-runtime")]
            notifications::detach_android_notifications(lease as u64);
            Ok(())
        })
    }
}
