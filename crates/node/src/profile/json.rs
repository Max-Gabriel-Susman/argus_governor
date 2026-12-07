//! A profile from its JSON file, as `profiles/` holds them, for the gateway
//! and for the tool that hands the node its profile in binary.

use std::fmt;
use std::format;
use std::string::{String, ToString};
use std::vec::Vec;

use serde::Deserialize;

use super::{GATES, Kind, Point, PointName, Profile, SCALE_FACTORS, Scale, WordOrder};

/// A profile, with the name its file gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub name: String,
    pub profile: Profile,
}

/// A profile, or why it can't be used.
pub fn parse(json: &str) -> Result<Named, ProfileError> {
    let file: File =
        serde_json::from_str(json).map_err(|e| ProfileError(format!("malformed profile: {e}")))?;
    from_file(file)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProfileError(pub String);

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProfileError {}

/// The profile file, as much of it as the site reads. Constants and ranges
/// are for the simulator.
#[derive(Deserialize)]
struct File {
    name: String,
    unit_id: u8,
    word_order: WordOrder,
    points: Vec<PointFile>,
    #[serde(default)]
    write_enable: Option<WriteEnableFile>,
}

#[derive(Deserialize)]
struct PointFile {
    point: String,
    address: u16,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    sf: Option<ScaleFile>,
    #[serde(default)]
    access: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ScaleFile {
    Fixed(i8),
    Register { address: u16 },
}

#[derive(Deserialize)]
struct WriteEnableFile {
    point: String,
    value: u16,
}

fn kind(name: &str) -> Option<Kind> {
    Some(match name {
        "int16" => Kind::Int16,
        "uint16" | "enum16" => Kind::Uint16,
        "int32" => Kind::Int32,
        "uint32" => Kind::Uint32,
        _ => return None,
    })
}

fn from_file(file: File) -> Result<Named, ProfileError> {
    // The checks say what's wrong in the file's own words (its point names
    // and type names); `Profile::check` makes the same ones again below,
    // as it does for a profile in binary.
    let point = |name: &str, role: Option<PointName>, writable: bool| {
        // A read-only point may sit at more than one address, with the
        // same value at each: the first one will do.
        let Some(p) = file.points.iter().find(|p| p.point == name) else {
            return Ok(None);
        };
        let kind = kind(&p.kind).ok_or_else(|| {
            ProfileError(format!(
                "point {name} has a type the site can't read: {}",
                p.kind
            ))
        })?;
        if role.is_some_and(PointName::signed) && !kind.signed() {
            return Err(ProfileError(format!(
                "point {name} goes either way and needs a signed type, not {}",
                p.kind
            )));
        }
        if writable && p.access.as_deref() != Some("rw") {
            return Err(ProfileError(format!("point {name} isn't writable")));
        }
        let scale = match p.sf {
            None => Scale::Fixed(0),
            Some(ScaleFile::Fixed(sf)) => Scale::Fixed(sf),
            Some(ScaleFile::Register { address }) => Scale::Register(address),
        };
        if !role.is_some_and(PointName::scaled) && scale != Scale::Fixed(0) {
            return Err(ProfileError(format!("point {name} takes no scale factor")));
        }
        if let Scale::Fixed(sf) = scale
            && !SCALE_FACTORS.contains(&sf)
        {
            return Err(ProfileError(format!(
                "scale factor {sf} for point {name} is outside -3 to 6"
            )));
        }
        if p.address.checked_add(kind.size() - 1).is_none() {
            return Err(ProfileError(format!(
                "point {name} runs past register 65535"
            )));
        }
        Ok(Some(Point {
            address: p.address,
            kind,
            scale,
        }))
    };
    let needed = |role: PointName, writable: bool| {
        let name = role.as_str();
        point(name, Some(role), writable)?
            .ok_or_else(|| ProfileError(format!("the profile has no {name} point")))
    };
    let mut gates = [None; 4];
    for (gate, &(role, _)) in gates.iter_mut().zip(&GATES) {
        *gate = point(role.as_str(), Some(role), true)?;
    }
    let unlock = match &file.write_enable {
        None => None,
        Some(rule) => {
            let p = point(&rule.point, None, true)?
                .ok_or_else(|| ProfileError(format!("the profile has no {} point", rule.point)))?;
            Some((p, rule.value))
        }
    };
    let profile = Profile {
        unit_id: file.unit_id,
        word_order: file.word_order,
        w: needed(PointName::W, false)?,
        var: needed(PointName::Var, false)?,
        soc: needed(PointName::Soc, false)?,
        wset: needed(PointName::Wset, true)?,
        varset: needed(PointName::Varset, true)?,
        heartbeat: needed(PointName::Heartbeat, true)?,
        enable: needed(PointName::Enable, true)?,
        gates,
        unlock,
    };
    profile.check().map_err(|e| ProfileError(e.to_string()))?;
    Ok(Named {
        name: file.name,
        profile,
    })
}
