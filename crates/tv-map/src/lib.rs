//! Offline photo map for Takeout Viewer.
//!
//! * `MapView` — egui widget: vector basemap from local PMTiles (rendered to textures on worker
//!   threads, sharp past the downloaded zoom via overzoom), density heatmap,
//!   pinch/pan/fling for touch, touchpad and mouse. Click/tap returns the media ids under it.
//! * `points::load` — geotagged media from library.db (read-only).
//! * `tv-map-fetch` — downloads the offline basemap around the photo locations into map.mbtiles
//!   (HTTP range reads of a Protomaps build; no external tools).

pub mod heat;
pub mod mbtiles;
pub mod mvt;
pub mod places;
pub mod pmtiles;
pub mod points;
pub mod render;
pub mod tiles;
pub mod view;

pub use points::{default_db, default_map_dir, load as load_points, GeoPoint};
pub use view::{Camera, Feed, MapResponse, MapView, Picked};
