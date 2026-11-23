//! Small client helpers for the native `org.freedesktop.login1` M1 service.
//!
//! Shared by `user/programs/loginctl.rs`, the D-Bus logind protocol test and
//! (for constants only) `logind` itself.  This is intentionally a typed view
//! of the documented M1 subset, not a general sd-login replacement.

#![allow(dead_code)]

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::conn::{Conn, ConnError};
use crate::wire::{self, Message, Value};

pub const LOGIN1_NAME: &str = "org.freedesktop.login1";
pub const MANAGER_PATH: &str = "/org/freedesktop/login1";
pub const MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
pub const SESSION_IFACE: &str = "org.freedesktop.login1.Session";
pub const SEAT_IFACE: &str = "org.freedesktop.login1.Seat";
pub const USER_IFACE: &str = "org.freedesktop.login1.User";
pub const SEAT0: &str = "seat0";
pub const SEAT0_PATH: &str = "/org/freedesktop/login1/seat/seat0";

pub fn session_path(id: &str) -> String {
    format!("/org/freedesktop/login1/session/{}", id)
}

pub fn user_path(uid: u32) -> String {
    format!("/org/freedesktop/login1/user/_{}", uid)
}

/// `org.freedesktop.DBus.Error.UnknownObject` etc. are returned as a normal
/// Message with `kind == TYPE_ERROR`; use [`conn::error_name`] and
/// [`conn::error_text`] on it.
pub fn call(
    c: &mut Conn,
    path: &str,
    iface: &str,
    member: &str,
    sig: &str,
    vals: &[Value],
) -> Result<Message, ConnError> {
    c.call(LOGIN1_NAME, path, iface, member, sig, vals)
}

pub fn call_manager(
    c: &mut Conn,
    member: &str,
    sig: &str,
    vals: &[Value],
) -> Result<Message, ConnError> {
    call(c, MANAGER_PATH, MANAGER_IFACE, member, sig, vals)
}

pub fn call_session(
    c: &mut Conn,
    id: &str,
    member: &str,
    sig: &str,
    vals: &[Value],
) -> Result<Message, ConnError> {
    call(c, &session_path(id), SESSION_IFACE, member, sig, vals)
}

pub fn get_property(
    c: &mut Conn,
    path: &str,
    iface: &str,
    name: &str,
) -> Result<Value, ConnError> {
    let m = c.call(
        LOGIN1_NAME,
        path,
        "org.freedesktop.DBus.Properties",
        "Get",
        "ss",
        &[Value::String(iface.to_string()), Value::String(name.to_string())],
    )?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("Properties.Get returned an error"));
    }
    let vals = m.values()?;
    match vals.first() {
        Some(Value::Variant(_, v)) => Ok((**v).clone()),
        _ => Err(ConnError::Wire("Properties.Get reply is not a variant")),
    }
}

/// Return `(name, value)` pairs in the service's property order.
pub fn get_all(
    c: &mut Conn,
    path: &str,
    iface: &str,
) -> Result<Vec<(String, Value)>, ConnError> {
    let m = c.call(
        LOGIN1_NAME,
        path,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        "s",
        &[Value::String(iface.to_string())],
    )?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("Properties.GetAll returned an error"));
    }
    let vals = m.values()?;
    let arr = vals
        .first()
        .and_then(Value::as_array)
        .ok_or(ConnError::Wire("GetAll reply is not an array"))?;
    let mut out = Vec::new();
    for item in arr {
        let Value::Struct(fields) = item else {
            return Err(ConnError::Wire("GetAll entry is not a struct"));
        };
        if fields.len() != 2 {
            return Err(ConnError::Wire("GetAll entry shape"));
        }
        let Some(name) = fields[0].as_str() else {
            return Err(ConnError::Wire("GetAll property name"));
        };
        let Value::Variant(_, v) = &fields[1] else {
            return Err(ConnError::Wire("GetAll property is not a variant"));
        };
        out.push((name.to_string(), (**v).clone()));
    }
    Ok(out)
}

pub struct SessionInfo {
    pub id: String,
    pub uid: u32,
    pub user: String,
    pub seat: String,
    pub path: String,
}

pub struct UserInfo {
    pub uid: u32,
    pub name: String,
    pub path: String,
}

pub struct SeatInfo {
    pub id: String,
    pub path: String,
}

pub struct InhibitorInfo {
    pub what: String,
    pub who: String,
    pub why: String,
    pub mode: String,
    pub uid: u32,
    pub pid: u32,
}

fn u32_field(fields: &[Value], i: usize) -> Result<u32, ConnError> {
    fields
        .get(i)
        .and_then(Value::as_u32)
        .ok_or(ConnError::Wire("reply field is not u32"))
}

fn str_field(fields: &[Value], i: usize) -> Result<String, ConnError> {
    fields
        .get(i)
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or(ConnError::Wire("reply field is not a string"))
}

pub fn list_sessions(c: &mut Conn) -> Result<Vec<SessionInfo>, ConnError> {
    let m = call_manager(c, "ListSessions", "", &[])?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("ListSessions returned an error"));
    }
    let vals = m.values()?;
    let arr = vals
        .first()
        .and_then(Value::as_array)
        .ok_or(ConnError::Wire("ListSessions reply shape"))?;
    let mut out = Vec::new();
    for item in arr {
        let Value::Struct(f) = item else {
            return Err(ConnError::Wire("ListSessions entry is not a struct"));
        };
        if f.len() != 5 {
            return Err(ConnError::Wire("ListSessions entry shape"));
        }
        out.push(SessionInfo {
            id: str_field(f, 0)?,
            uid: u32_field(f, 1)?,
            user: str_field(f, 2)?,
            seat: str_field(f, 3)?,
            path: str_field(f, 4)?,
        });
    }
    Ok(out)
}

pub fn list_users(c: &mut Conn) -> Result<Vec<UserInfo>, ConnError> {
    let m = call_manager(c, "ListUsers", "", &[])?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("ListUsers returned an error"));
    }
    let vals = m.values()?;
    let arr = vals
        .first()
        .and_then(Value::as_array)
        .ok_or(ConnError::Wire("ListUsers reply shape"))?;
    let mut out = Vec::new();
    for item in arr {
        let Value::Struct(f) = item else {
            return Err(ConnError::Wire("ListUsers entry is not a struct"));
        };
        if f.len() != 3 {
            return Err(ConnError::Wire("ListUsers entry shape"));
        }
        out.push(UserInfo {
            uid: u32_field(f, 0)?,
            name: str_field(f, 1)?,
            path: str_field(f, 2)?,
        });
    }
    Ok(out)
}

pub fn list_seats(c: &mut Conn) -> Result<Vec<SeatInfo>, ConnError> {
    let m = call_manager(c, "ListSeats", "", &[])?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("ListSeats returned an error"));
    }
    let vals = m.values()?;
    let arr = vals
        .first()
        .and_then(Value::as_array)
        .ok_or(ConnError::Wire("ListSeats reply shape"))?;
    let mut out = Vec::new();
    for item in arr {
        let Value::Struct(f) = item else {
            return Err(ConnError::Wire("ListSeats entry is not a struct"));
        };
        if f.len() != 2 {
            return Err(ConnError::Wire("ListSeats entry shape"));
        }
        out.push(SeatInfo {
            id: str_field(f, 0)?,
            path: str_field(f, 1)?,
        });
    }
    Ok(out)
}

pub fn list_inhibitors(c: &mut Conn) -> Result<Vec<InhibitorInfo>, ConnError> {
    let m = call_manager(c, "ListInhibitors", "", &[])?;
    if m.kind == wire::TYPE_ERROR {
        return Err(ConnError::Wire("ListInhibitors returned an error"));
    }
    let vals = m.values()?;
    let arr = vals
        .first()
        .and_then(Value::as_array)
        .ok_or(ConnError::Wire("ListInhibitors reply shape"))?;
    let mut out = Vec::new();
    for item in arr {
        let Value::Struct(f) = item else {
            return Err(ConnError::Wire("ListInhibitors entry is not a struct"));
        };
        if f.len() != 6 {
            return Err(ConnError::Wire("ListInhibitors entry shape"));
        }
        out.push(InhibitorInfo {
            what: str_field(f, 0)?,
            who: str_field(f, 1)?,
            why: str_field(f, 2)?,
            mode: str_field(f, 3)?,
            uid: u32_field(f, 4)?,
            pid: u32_field(f, 5)?,
        });
    }
    Ok(out)
}
