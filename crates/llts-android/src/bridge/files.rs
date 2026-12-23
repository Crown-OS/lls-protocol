use super::{registry::instance, run};
use crate::command::Command;
use crate::error::BridgeError;
use crate::util::device_hex::parse_device_hex;
use jni::EnvUnowned;
use jni::objects::{JClass, JString};
use jni::sys::{jint, jlong};
use llts_node::multipath::medium::LaneProfile;
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_crownos_link_llts_Llts_nativeSendFile<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    peer: JString<'local>,
    path: JString<'local>,
) -> jlong {
    run(&mut env, |env| {
        let peer = parse_device_hex(&peer.try_to_string(env)?)?;
        let path = path.try_to_string(env)?.into();
        let (outcome, result) = mpsc::sync_channel(1);
        instance(handle)?.send(Command::SendFile {
            peer,
            path,
            outcome,
        })?;
        Ok(jlong::from(
            result
                .recv_timeout(std::time::Duration::from_secs(2))
                .map_err(|_| BridgeError::NotRunning)??,
        ))
    })
}

/// Kotlin takes ownership of the returned socket and pumps the platform stream.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_crownos_link_llts_Llts_nativeOpenLane<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    peer: JString<'local>,
    medium: jint,
) -> jint {
    run(&mut env, |env| {
        let peer = parse_device_hex(&peer.try_to_string(env)?)?;
        let profile = match medium {
            4 => LaneProfile::USB_ACCESSORY,
            6 => LaneProfile::BLUETOOTH_RFCOMM,
            7 => LaneProfile::BLUETOOTH_L2CAP,
            _ => {
                return Err(BridgeError::UnknownName {
                    what: "lane medium",
                    name: medium.to_string(),
                });
            }
        };
        let (stream, other) = UnixStream::pair()?;
        let (outcome, result) = mpsc::sync_channel(1);
        instance(handle)?.send(Command::OpenLane {
            peer,
            profile,
            stream,
            outcome,
        })?;
        result
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|_| BridgeError::NotRunning)??;
        Ok(other.into_raw_fd())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_crownos_link_llts_Llts_nativeCancelFile<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    peer: JString<'local>,
    id: jlong,
) {
    run(&mut env, |env| {
        instance(handle)?.send(Command::CancelFile {
            peer: parse_device_hex(&peer.try_to_string(env)?)?,
            id: u32::try_from(id)
                .map_err(|_| std::io::ErrorKind::InvalidInput)
                .map_err(std::io::Error::from)?,
        })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_crownos_link_llts_Llts_nativeAdvertisePsm<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    peer: JString<'local>,
    psm: jint,
) {
    run(&mut env, |env| {
        let psm = u8::try_from(psm)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        instance(handle)?.send(Command::AdvertiseL2cap {
            peer: parse_device_hex(&peer.try_to_string(env)?)?,
            psm,
        })
    })
}
