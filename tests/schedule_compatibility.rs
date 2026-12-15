use gtfs_realtime::FeedMessage;
use marta_gtfs_rt::{MartaGtfsRt, MartaTrainRow};
use prost::Message;

fn rows(event_date: &str) -> Vec<MartaTrainRow> {
    [
        ("Five Points", "12:04:00 AM", "180"),
        ("Airport", "12:09:00 AM", "480"),
    ]
    .into_iter()
    .map(|(station, next_arr, waiting_seconds)| MartaTrainRow {
        destination: "Airport".into(),
        direction: "S".into(),
        event_time: format!("{event_date} 12:01:00 AM"),
        is_realtime: "true".into(),
        line: "GOLD".into(),
        next_arr: next_arr.into(),
        station: station.into(),
        train_id: "302".into(),
        waiting_seconds: waiting_seconds.into(),
        waiting_time: String::new(),
        delay: "T0S".into(),
        latitude: Some("33.753".into()),
        longitude: Some("-84.391".into()),
    })
    .collect()
}

#[test]
fn parsed_calendar_exceptions_and_overnight_predictions_round_trip() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/night_service");
    let gtfs = gtfs_structures::Gtfs::from_path(path).expect("valid offline GTFS");
    assert_eq!(
        gtfs.trips["special-night"].stop_times[0].arrival_time,
        Some(86_640)
    );

    for (event_date, service_date, trip_id) in [
        ("09/15/2026", "20260914", "regular"),
        ("09/16/2026", "20260915", "special-night"),
        ("09/17/2026", "20260916", "regular"),
    ] {
        // Use a fresh converter so cached assignments cannot mask calendar handling.
        let converter = MartaGtfsRt::new(&gtfs);
        assert_eq!(converter.index().indexed_trip_count(), 2);
        let result = converter.process_rows(rows(event_date));
        assert_eq!(result.diagnostics.matched_trains, 1);
        let decoded = FeedMessage::decode(result.trip_updates.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded.header.gtfs_realtime_version, "2.0");
        assert_eq!(decoded.entity.len(), 1);
        let update = decoded.entity[0].trip_update.as_ref().unwrap();
        assert_eq!(update.trip.trip_id.as_deref(), Some(trip_id));
        assert_eq!(update.trip.route_id.as_deref(), Some("GOLD"));
        assert_eq!(update.trip.start_date.as_deref(), Some(service_date));
        assert_eq!(update.trip.direction_id, Some(1));
        assert_eq!(update.stop_time_update.len(), 2);
        assert_eq!(update.stop_time_update[0].stop_id.as_deref(), Some("FIVE"));
        assert_eq!(update.stop_time_update[0].stop_sequence, Some(1));
        assert_eq!(update.stop_time_update[1].stop_id.as_deref(), Some("AIR"));
        let first = update.stop_time_update[0].arrival.as_ref().unwrap();
        let second = update.stop_time_update[1].arrival.as_ref().unwrap();
        assert_eq!(first.delay, Some(0));
        assert_eq!(second.time.unwrap() - first.time.unwrap(), 300);
        if service_date == "20260915" {
            let expected = "2026-09-16T04:04:00Z".parse::<jiff::Timestamp>().unwrap();
            assert_eq!(first.time, Some(expected.as_second()));
        }
        let vehicles =
            FeedMessage::decode(result.vehicle_positions.encode_to_vec().as_slice()).unwrap();
        assert_eq!(vehicles.entity.len(), 1);
        let vehicle = vehicles.entity[0].vehicle.as_ref().unwrap();
        assert_eq!(
            vehicle.trip.as_ref().unwrap().trip_id.as_deref(),
            Some(trip_id)
        );
        assert_eq!(vehicle.vehicle.as_ref().unwrap().id.as_deref(), Some("302"));
        assert!(vehicle.position.is_some());
    }

    let converter = MartaGtfsRt::new(&gtfs);
    assert_eq!(
        converter
            .process_rows(rows("09/18/2026"))
            .diagnostics
            .matched_trains,
        0
    );
}
