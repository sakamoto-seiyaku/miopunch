#[cfg_attr(not(any(test, feature = "host-runtime")), allow(dead_code))]
pub(crate) mod downloads;

#[cfg(target_os = "android")]
mod jni;
#[cfg(target_os = "android")]
pub(crate) use jni::*;

#[cfg(any(test, feature = "host-runtime"))]
mod lease;

#[cfg(any(test, feature = "host-runtime"))]
pub(crate) use lease::AndroidHostSnapshot;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum AndroidHostState {
    Running,
    Starting,
    Stopping,
    #[default]
    Stopped,
    Failed(String),
}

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
    pub extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeNotificationCanInvoke(
        mut env: JNIEnv,
        _: JClass,
        lease: jlong,
        session: jlong,
        recipient: JString,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            #[cfg(feature = "host-runtime")]
            return Ok(nullable_string(env, &recipient)?.is_some_and(|peer| {
                notifications::can_invoke(lease as u64, NotificationCounter(session as u64), &peer)
            }) as jboolean);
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
