//! Google Takeout `supplemental-metadata` JSON.

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    title: Option<String>,
    description: Option<String>,
    photo_taken_time: Option<Ts>,
    creation_time: Option<Ts>,
    geo_data: Option<Geo>,
    geo_data_exif: Option<Geo>,
    #[serde(default)]
    people: Vec<Person>,
    #[serde(default)]
    favorited: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    trashed: bool,
    google_photos_origin: Option<Origin>,
    created_by: Option<serde_json::Value>,
}

/// `googlePhotosOrigin.mobileUpload.deviceFolder.localFolderName`: the
/// phone folder it was backed up from (Camera, Screenshots, WhatsApp Images…).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Origin {
    mobile_upload: Option<MobileUpload>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MobileUpload {
    device_folder: Option<DeviceFolder>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceFolder {
    local_folder_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Ts {
    timestamp: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Geo {
    latitude: Option<f64>,
    longitude: Option<f64>,
    altitude: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Person {
    name: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Sidecar {
    pub title: Option<String>,
    pub description: Option<String>,
    /// Unix seconds, UTC.
    pub taken: Option<i64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub alt: Option<f64>,
    pub people: Vec<String>,
    pub favorited: bool,
    pub archived: bool,
    pub trashed: bool,
    /// The phone folder it was uploaded from ("Screenshots", "WhatsApp Images").
    pub folder: Option<String>,
    /// Made by this app (`meta_edit::create_sidecar`): matched by exact name only.
    pub own: bool,
}

fn ts(t: &Option<Ts>) -> Option<i64> {
    t.as_ref()?.timestamp.as_ref()?.trim().parse().ok().filter(|&v: &i64| v != 0)
}

/// Takeout writes 0,0 when there is no location.
fn geo(g: &Option<Geo>) -> Option<(f64, f64, Option<f64>)> {
    let g = g.as_ref()?;
    let (lat, lon) = (g.latitude?, g.longitude?);
    if lat == 0.0 && lon == 0.0 {
        return None;
    }
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    Some((lat, lon, g.altitude))
}

pub fn parse(bytes: &[u8]) -> anyhow::Result<Sidecar> {
    let r: Raw = serde_json::from_slice(bytes)?;
    let loc = geo(&r.geo_data).or_else(|| geo(&r.geo_data_exif));
    let mut people: Vec<String> = r
        .people
        .into_iter()
        .filter_map(|p| p.name)
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    people.sort();
    people.dedup();
    let folder = r
        .google_photos_origin
        .and_then(|o| o.mobile_upload)
        .and_then(|m| m.device_folder)
        .and_then(|d| d.local_folder_name)
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty());
    Ok(Sidecar {
        title: r.title,
        description: r.description.filter(|d| !d.is_empty()),
        taken: ts(&r.photo_taken_time).or_else(|| ts(&r.creation_time)),
        lat: loc.map(|l| l.0),
        lon: loc.map(|l| l.1),
        alt: loc.and_then(|l| l.2),
        people,
        favorited: r.favorited,
        archived: r.archived,
        trashed: r.trashed,
        folder,
        own: r.created_by.as_ref().and_then(|v| v.as_str()) == Some("ZimaView"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_takeout_sample() {
        let j = br#"{
          "title": "20170128_142235.mp4", "description": "",
          "imageViews": "3",
          "creationTime": {"timestamp": "1485620000", "formatted": "x"},
          "photoTakenTime": {"timestamp": "1485601355", "formatted": "x"},
          "geoData": {"latitude": 0.0, "longitude": 0.0, "altitude": 0.0, "latitudeSpan": 0.0, "longitudeSpan": 0.0},
          "geoDataExif": {"latitude": 24.86, "longitude": 67.01, "altitude": 12.0},
          "people": [{"name": "Sara"}, {"name": "Ali"}, {"name": "Sara"}],
          "url": "https://photos.google.com/photo/x",
          "googlePhotosOrigin": {"mobileUpload": {"deviceType": "ANDROID_PHONE"}},
          "favorited": true
        }"#;
        let s = parse(j).unwrap();
        assert_eq!(s.taken, Some(1485601355));
        assert_eq!((s.lat, s.lon), (Some(24.86), Some(67.01)));
        assert_eq!(s.people, vec!["Ali", "Sara"]);
        assert!(s.favorited && !s.archived);
        assert_eq!(s.description, None);
        assert_eq!(s.folder, None);
    }

    #[test]
    fn reads_the_phone_folder() {
        let j = br#"{"googlePhotosOrigin": {"mobileUpload": {"deviceFolder": {"localFolderName": "Screenshots"}, "deviceType": "ANDROID_PHONE"}}}"#;
        assert_eq!(parse(j).unwrap().folder.as_deref(), Some("Screenshots"));
        let j = br#"{"googlePhotosOrigin": {"mobileUpload": {"deviceFolder": {"localFolderName": ""}}}}"#;
        assert_eq!(parse(j).unwrap().folder, None);
        let j = br#"{"googlePhotosOrigin": {"fromPartnerSharing": {}}}"#;
        assert_eq!(parse(j).unwrap().folder, None);
    }

    #[test]
    fn zero_geo_is_none() {
        let s = parse(br#"{"geoData":{"latitude":0.0,"longitude":0.0}}"#).unwrap();
        assert_eq!(s.lat, None);
    }
}
