//! MARTA rail realtime -> GTFS-Realtime converter.
//!
//! The expensive work happens once in [`MartaScheduleIndex::build`]. A continuously running
//! process should keep one [`MartaGtfsRt`] alive across polls so the static GTFS pattern index
//! and short-lived `TRAIN_ID -> trip_id` assignments are reused.

mod consists;
mod index;
mod matcher;
mod models;
mod time;

pub use index::MartaScheduleIndex;
pub use matcher::MatcherConfig;
pub use models::MartaTrainRow;

use crate::index::{TripIndex, normalize_line, normalize_station_name};
use crate::matcher::{group_live_rows, match_train};
use crate::time::{parse_delay_seconds, parse_event_time, parse_next_arrival};
use gtfs_realtime::trip_update::{StopTimeEvent, StopTimeUpdate};
use gtfs_realtime::{
    FeedEntity, FeedHeader, FeedMessage, Position, TripDescriptor, TripUpdate, VehicleDescriptor,
    VehiclePosition,
};
use gtfs_structures::Gtfs;
use jiff::{Timestamp, civil::Date};
use std::collections::HashMap;
use std::error::Error;
use std::sync::Mutex;

pub const MARTA_RAIL_REALTIME_URL: &str = "https://developerservices.itsmarta.com/mcsmrail/itsmarta/railrealtimearrivals/developerservices/traindata";

pub type MartaError = Box<dyn Error + Send + Sync>;

#[derive(Clone, Debug)]
pub struct MartaConfig {
    pub realtime_url: String,
    pub matcher: MatcherConfig,
    /// A train ID can be reused when a physical train turns back. Cached assignments are only
    /// hints and are revalidated against stop order + schedule times before reuse.
    pub assignment_ttl_seconds: i64,
}

impl Default for MartaConfig {
    fn default() -> Self {
        Self {
            realtime_url: MARTA_RAIL_REALTIME_URL.to_string(),
            matcher: MatcherConfig::default(),
            assignment_ttl_seconds: 20 * 60,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MartaDiagnostics {
    pub received_rows: usize,
    pub ignored_non_realtime_rows: usize,
    pub matched_trains: usize,
    pub unmatched_trains: usize,
    pub unmatched_train_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct MartaGtfsRtResults {
    pub trip_updates: FeedMessage,
    pub vehicle_positions: FeedMessage,
    pub alerts: FeedMessage,
    pub diagnostics: MartaDiagnostics,
}

#[derive(Clone, Debug)]
struct CachedAssignment {
    trip_index: TripIndex,
    service_date: Date,
    line: String,
    direction: String,
    destination: String,
    last_seen_unix: i64,
}

/// Stateful converter recommended for a continuously running poller/service.
pub struct MartaGtfsRt {
    index: MartaScheduleIndex,
    config: MartaConfig,
    assignments: Mutex<HashMap<String, CachedAssignment>>,
}

impl MartaGtfsRt {
    /// Build the rail-only static index once. MARTA's rail routes use GTFS route_type=1
    /// (`RouteType::Subway`), so buses and the streetcar are not indexed.
    pub fn new(gtfs: &Gtfs) -> Self {
        Self::with_config(gtfs, MartaConfig::default())
    }

    pub fn with_config(gtfs: &Gtfs, config: MartaConfig) -> Self {
        Self {
            index: MartaScheduleIndex::build(gtfs),
            config,
            assignments: Mutex::new(HashMap::new()),
        }
    }

    pub fn index(&self) -> &MartaScheduleIndex {
        &self.index
    }

    /// Fetch the MARTA REST endpoint. The API key is sent as a query parameter and is never
    /// stored in the converter.
    pub async fn fetch(
        &self,
        client: &reqwest::Client,
        api_key: &str,
    ) -> Result<MartaGtfsRtResults, MartaError> {
        let arrivals = async {
            let response = rail_realtime_request(client, &self.config.realtime_url, api_key)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?
                .error_for_status()
                .map_err(reqwest::Error::without_url)?;
            let rows = response
                .json::<Vec<MartaTrainRow>>()
                .await
                .map_err(reqwest::Error::without_url)?;
            Ok::<_, MartaError>(rows)
        };
        let (rows, consists) = tokio::join!(arrivals, consists::fetch(client));
        Ok(self.process_with_consists(rows?, &consists.unwrap_or_default()))
    }

    /// Convert an already-fetched MARTA JSON response. This is useful for tests, replay and
    /// deployments where HTTP fetching is handled outside the library.
    pub fn process_rows(&self, rows: Vec<MartaTrainRow>) -> MartaGtfsRtResults {
        self.process_with_consists(rows, &HashMap::new())
    }

    fn process_with_consists(
        &self,
        rows: Vec<MartaTrainRow>,
        consists: &consists::Consists,
    ) -> MartaGtfsRtResults {
        let received_rows = rows.len();
        let (groups, ignored_non_realtime_rows) = group_live_rows(rows);
        let mut trip_update_entities = Vec::with_capacity(groups.len());
        let mut vehicle_entities = Vec::with_capacity(groups.len());
        let mut unmatched_train_ids = Vec::new();
        let mut matched_trains = 0usize;

        for group in groups {
            let Some(first) = group.first() else {
                continue;
            };
            let train_id = first.train_id.trim().to_string();
            let line = normalize_line(&first.line);
            let direction = first.direction.trim().to_ascii_uppercase();
            let destination = normalize_station_name(&first.destination);
            let latest_event_unix = group
                .iter()
                .filter_map(|row| parse_event_time(&row.event_time).map(|time| time.as_second()))
                .max()
                .unwrap_or_else(current_unix_i64);

            let preferred = {
                let cache = self
                    .assignments
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.get(&train_id).and_then(|cached| {
                    let age = latest_event_unix.saturating_sub(cached.last_seen_unix);
                    (age <= self.config.assignment_ttl_seconds
                        && cached.line == line
                        && cached.direction == direction
                        && cached.destination == destination)
                        .then_some((cached.trip_index, cached.service_date))
                })
            };

            let Some(matched) = match_train(&self.index, &group, &self.config.matcher, preferred)
            else {
                unmatched_train_ids.push(train_id);
                continue;
            };

            let trip = &self.index.trips[matched.trip_index];
            let descriptor = TripDescriptor {
                trip_id: Some(trip.trip_id.clone()),
                route_id: Some(trip.route_id.clone()),
                direction_id: trip.direction_id,
                start_time: None,
                start_date: Some(matched.service_date.strftime("%Y%m%d").to_string()),
                schedule_relationship: None,
                modified_trip: None,
            };
            let vehicle_id = consists::vehicle_id(consists, &train_id, latest_event_unix);
            let vehicle_descriptor = VehicleDescriptor {
                id: Some(vehicle_id.clone()),
                label: Some(vehicle_id),
                license_plate: None,
                wheelchair_accessible: None,
            };

            let mut stop_time_updates = Vec::with_capacity(matched.row_stop_positions.len());
            for &(row_index, stop_index) in &matched.row_stop_positions {
                let Some(row) = group.get(row_index) else {
                    continue;
                };
                let Some(event_time) = parse_event_time(&row.event_time) else {
                    continue;
                };
                let waiting_seconds = row.waiting_seconds.trim().parse::<i64>().ok();
                let Some(predicted_arrival) =
                    parse_next_arrival(&event_time, &row.next_arr, waiting_seconds)
                else {
                    continue;
                };
                let delay = parse_delay_seconds(&row.delay);
                let Some(stop_id) = trip.stop_ids.get(stop_index).cloned() else {
                    continue;
                };
                let stop_sequence = trip.stop_sequences.get(stop_index).copied();

                stop_time_updates.push(StopTimeUpdate {
                    stop_sequence,
                    stop_id: Some(stop_id),
                    arrival: Some(StopTimeEvent {
                        delay: delay.and_then(|value| i32::try_from(value).ok()),
                        time: Some(predicted_arrival.as_second()),
                        uncertainty: None,
                        scheduled_time: None,
                    }),
                    departure: None,
                    departure_occupancy_status: None,
                    schedule_relationship: None,
                    stop_time_properties: None,
                });
            }
            stop_time_updates.sort_by_key(|update| update.stop_sequence.unwrap_or(u32::MAX));

            trip_update_entities.push(FeedEntity {
                id: format!("marta-{train_id}-tu"),
                is_deleted: None,
                trip_update: Some(TripUpdate {
                    trip: descriptor.clone(),
                    vehicle: Some(vehicle_descriptor.clone()),
                    stop_time_update: stop_time_updates,
                    timestamp: u64::try_from(latest_event_unix).ok(),
                    delay: None,
                    trip_properties: None,
                }),
                vehicle: None,
                alert: None,
                shape: None,
                stop: None,
                trip_modifications: None,
            });

            let position = group
                .iter()
                .filter_map(|row| {
                    let event = parse_event_time(&row.event_time)?;
                    let lat = row.latitude.as_deref()?.trim().parse::<f32>().ok()?;
                    let lon = row.longitude.as_deref()?.trim().parse::<f32>().ok()?;
                    Some((event.as_second(), lat, lon))
                })
                .max_by_key(|(timestamp, _, _)| *timestamp)
                .map(|(_, lat, lon)| Position {
                    latitude: lat,
                    longitude: lon,
                    bearing: None,
                    odometer: None,
                    speed: None,
                });

            vehicle_entities.push(FeedEntity {
                id: format!("marta-{train_id}-vp"),
                is_deleted: None,
                trip_update: None,
                vehicle: Some(VehiclePosition {
                    trip: Some(descriptor),
                    vehicle: Some(vehicle_descriptor),
                    position,
                    current_stop_sequence: None,
                    stop_id: None,
                    current_status: None,
                    timestamp: u64::try_from(latest_event_unix).ok(),
                    congestion_level: None,
                    occupancy_status: None,
                    occupancy_percentage: None,
                    multi_carriage_details: vec![],
                }),
                alert: None,
                shape: None,
                stop: None,
                trip_modifications: None,
            });

            {
                let mut cache = self
                    .assignments
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cache.insert(
                    train_id,
                    CachedAssignment {
                        trip_index: matched.trip_index,
                        service_date: matched.service_date,
                        line,
                        direction,
                        destination,
                        last_seen_unix: latest_event_unix,
                    },
                );
                cache.retain(|_, cached| {
                    latest_event_unix.saturating_sub(cached.last_seen_unix)
                        <= self.config.assignment_ttl_seconds * 3
                });
            }
            matched_trains += 1;
        }

        let header = feed_header();
        let unmatched_trains = unmatched_train_ids.len();
        MartaGtfsRtResults {
            trip_updates: FeedMessage {
                header: header.clone(),
                entity: trip_update_entities,
            },
            vehicle_positions: FeedMessage {
                header: header.clone(),
                entity: vehicle_entities,
            },
            alerts: FeedMessage {
                header,
                entity: Vec::new(),
            },
            diagnostics: MartaDiagnostics {
                received_rows,
                ignored_non_realtime_rows,
                matched_trains,
                unmatched_trains,
                unmatched_train_ids,
            },
        }
    }
}

/// Compatibility/convenience function mirroring the style of the Amtrak/VIA libraries.
/// For repeated polling, prefer constructing [`MartaGtfsRt`] once so the index and assignment
/// cache are reused.
pub async fn fetch_marta_gtfs_rt(
    gtfs: &Gtfs,
    client: &reqwest::Client,
    api_key: &str,
) -> Result<MartaGtfsRtResults, MartaError> {
    MartaGtfsRt::new(gtfs).fetch(client, api_key).await
}

fn rail_realtime_request(
    client: &reqwest::Client,
    realtime_url: &str,
    api_key: &str,
) -> reqwest::RequestBuilder {
    client.get(realtime_url).query(&[("apiKey", api_key)])
}

fn feed_header() -> FeedHeader {
    FeedHeader {
        gtfs_realtime_version: "2.0".to_string(),
        incrementality: None,
        timestamp: Some(u64::try_from(current_unix_i64()).unwrap_or_default()),
        feed_version: None,
    }
}

fn current_unix_i64() -> i64 {
    Timestamp::now().as_second().max(0)
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use prost::Message;

    #[test]
    fn default_rail_request_uses_mcsmrail_endpoint() {
        let config = MartaConfig::default();
        let client = reqwest::Client::new();
        // Reserved characters must round-trip through query serialization.
        let api_key = "test+key&value=1";
        let request = rail_realtime_request(&client, &config.realtime_url, api_key)
            .build()
            .expect("failed to build MARTA request");
        let url = request.url();

        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("developerservices.itsmarta.com"));
        assert_eq!(url.port_or_known_default(), Some(443));
        assert_eq!(
            url.path(),
            "/mcsmrail/itsmarta/railrealtimearrivals/developerservices/traindata"
        );
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            vec![("apiKey".into(), api_key.into())]
        );
    }

    /// End-to-end live MARTA test.
    ///
    /// This test:
    /// 1. Downloads the current MARTA static GTFS.
    /// 2. Builds the MARTA rail schedule index.
    /// 3. Fetches the live MARTA rail API.
    /// 4. Matches realtime trains to GTFS trips.
    /// 5. Generates GTFS-RT TripUpdates and VehiclePositions.
    /// 6. Verifies that the generated protobuf messages serialize.
    ///
    /// Run with:
    ///
    /// MARTA_API_KEY="your-key" \
    /// cargo test live_marta_end_to_end -- --ignored --nocapture
    ///
    /// It is ignored by default because it requires network access and an API key.
    #[tokio::test]
    #[ignore]
    async fn live_marta_end_to_end() {
        const GTFS_URL: &str = "https://itsmarta.com/google_transit_feed/google_transit.zip";

        println!("======================================================");
        println!("MARTA GTFS-RT LIVE END-TO-END TEST");
        println!("======================================================");

        let api_key =
            std::env::var("MARTA_API_KEY").expect("MARTA_API_KEY environment variable must be set");

        println!("1. Downloading static MARTA GTFS...");
        println!("   {GTFS_URL}");

        let gtfs = gtfs_structures::Gtfs::from_url_async(GTFS_URL)
            .await
            .expect("failed to download or parse MARTA static GTFS");

        println!("   GTFS loaded successfully");
        println!("   routes: {}", gtfs.routes.len());
        println!("   trips:  {}", gtfs.trips.len());
        println!("   stops:  {}", gtfs.stops.len());

        assert!(
            !gtfs.routes.is_empty(),
            "MARTA static GTFS contained no routes"
        );
        assert!(
            !gtfs.trips.is_empty(),
            "MARTA static GTFS contained no trips"
        );
        assert!(
            !gtfs.stops.is_empty(),
            "MARTA static GTFS contained no stops"
        );

        println!();
        println!("2. Building MARTA schedule index...");

        let converter = MartaGtfsRt::new(&gtfs);

        println!("   schedule index built successfully");

        println!();
        println!("3. Fetching MARTA realtime API...");
        println!("   {}", MARTA_RAIL_REALTIME_URL);

        let client = reqwest::Client::builder()
            .user_agent("marta-gtfs-rt-live-test/0.1")
            .build()
            .expect("failed to build reqwest client");

        let result = converter
            .fetch(&client, &api_key)
            .await
            .expect("MARTA realtime fetch/conversion failed");

        println!();
        println!("4. Diagnostics");
        println!("------------------------------------------------------");
        println!(
            "received rows:             {}",
            result.diagnostics.received_rows
        );
        println!(
            "ignored non-realtime rows: {}",
            result.diagnostics.ignored_non_realtime_rows
        );
        println!(
            "matched trains:            {}",
            result.diagnostics.matched_trains
        );
        println!(
            "unmatched trains:          {}",
            result.diagnostics.unmatched_trains
        );

        if !result.diagnostics.unmatched_train_ids.is_empty() {
            println!(
                "unmatched train IDs:       {:?}",
                result.diagnostics.unmatched_train_ids
            );
        }

        println!();
        println!("5. GTFS-Realtime output");
        println!("------------------------------------------------------");
        println!(
            "TripUpdate entities:       {}",
            result.trip_updates.entity.len()
        );
        println!(
            "VehiclePosition entities:  {}",
            result.vehicle_positions.entity.len()
        );
        println!("Alert entities:            {}", result.alerts.entity.len());

        /*
         * Every successfully matched train currently produces exactly:
         *
         *   1 TripUpdate
         *   1 VehiclePosition
         */
        assert_eq!(
            result.trip_updates.entity.len(),
            result.diagnostics.matched_trains,
            "matched train count does not equal TripUpdate count"
        );

        assert_eq!(
            result.vehicle_positions.entity.len(),
            result.diagnostics.matched_trains,
            "matched train count does not equal VehiclePosition count"
        );

        println!();
        println!("6. Inspecting matched trips");
        println!("------------------------------------------------------");

        for entity in &result.trip_updates.entity {
            let trip_update = entity
                .trip_update
                .as_ref()
                .expect("TripUpdate entity did not contain TripUpdate");

            let trip_id = trip_update.trip.trip_id.as_deref().unwrap_or("<missing>");

            let route_id = trip_update.trip.route_id.as_deref().unwrap_or("<missing>");

            let start_date = trip_update
                .trip
                .start_date
                .as_deref()
                .unwrap_or("<missing>");

            println!(
                "entity={} trip={} route={} date={} stops={}",
                entity.id,
                trip_id,
                route_id,
                start_date,
                trip_update.stop_time_update.len()
            );

            assert!(
                trip_update.trip.trip_id.is_some(),
                "matched TripUpdate has no trip_id"
            );

            assert!(
                trip_update.trip.route_id.is_some(),
                "matched TripUpdate has no route_id"
            );

            assert!(
                trip_update.trip.start_date.is_some(),
                "matched TripUpdate has no start_date"
            );

            for stop in &trip_update.stop_time_update {
                println!(
                    "    seq={:?} stop={:?} arrival={:?}",
                    stop.stop_sequence,
                    stop.stop_id,
                    stop.arrival.as_ref().and_then(|arrival| arrival.time)
                );

                assert!(stop.stop_id.is_some(), "StopTimeUpdate is missing stop_id");

                assert!(
                    stop.arrival
                        .as_ref()
                        .and_then(|arrival| arrival.time)
                        .is_some(),
                    "StopTimeUpdate is missing predicted arrival time"
                );
            }
        }

        println!();
        println!("7. Testing protobuf serialization...");

        let trip_update_bytes = result.trip_updates.encode_to_vec();
        let vehicle_bytes = result.vehicle_positions.encode_to_vec();
        let alert_bytes = result.alerts.encode_to_vec();

        println!("   TripUpdates:      {} bytes", trip_update_bytes.len());
        println!("   VehiclePositions: {} bytes", vehicle_bytes.len());
        println!("   Alerts:           {} bytes", alert_bytes.len());

        assert!(
            !trip_update_bytes.is_empty(),
            "TripUpdate protobuf serialization produced zero bytes"
        );

        assert!(
            !vehicle_bytes.is_empty(),
            "VehiclePosition protobuf serialization produced zero bytes"
        );

        /*
         * This is deliberately strict.
         *
         * If the endpoint returned realtime observations but we matched zero
         * trains, the schedule matcher probably needs investigation.
         *
         * If MARTA is outside service hours and returns zero rows, this gives
         * you a distinct error instead.
         */
        assert!(
            result.diagnostics.received_rows > 0,
            "MARTA returned zero realtime rows. The library/API may be fine, \
             but rerun this test while MARTA rail service is operating."
        );

        assert!(
            result.diagnostics.matched_trains > 0,
            "MARTA returned realtime data, but ZERO trains matched the static \
             GTFS schedule. Check the matching algorithm and diagnostic output above."
        );

        println!();
        println!("======================================================");
        println!("SUCCESS");
        println!(
            "{} realtime rows -> {} matched trains -> {} TripUpdates",
            result.diagnostics.received_rows,
            result.diagnostics.matched_trains,
            result.trip_updates.entity.len()
        );
        println!("======================================================");
    }
}
