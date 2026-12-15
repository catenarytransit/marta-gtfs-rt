use jiff::Timestamp;
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};

pub(super) type Consists = HashMap<String, (i64, String)>;

const EXTENSIONS: &str = concat!(
    r#"{"clientLibrary":{"name":"@apollo/client","version":"4.3.1"},"#,
    r#""persistedQuery":{"version":1,"sha256Hash":""#,
    "ab7d3eca521db64b9b12e85a951f2c3ae27a1b6db27d0d55647004930dc935c2",
    r#""}}"#,
);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Position {
    vehicle_id: String,
    event_time: String,
    consist: Vec<String>,
}

pub(super) async fn fetch(client: &reqwest::Client) -> Result<Consists, reqwest::Error> {
    let response = client
        .get("https://itsmarta.com/ride/graphql")
        .query(&[
            ("operationName", "GetVehiclePositions"),
            ("variables", "{}"),
            ("extensions", EXTENSIONS),
        ])
        .timeout(Duration::from_secs(2))
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    Ok(parse(response))
}

fn parse(mut response: serde_json::Value) -> Consists {
    let mut result = Consists::new();
    let Some(positions) = response.pointer_mut("/data/vehiclePositions").and_then(|v| v.as_array_mut()) else {
        return result;
    };
    for row in positions {
        let Ok(position) = serde_json::from_value::<Position>(row.take()) else {
            continue;
        };
        let Ok(time) = position.event_time.parse::<Timestamp>() else {
            continue;
        };
        let id = position.vehicle_id.trim();
        let cars: Vec<_> = position.consist.iter().map(|s| s.trim()).collect();
        if id.is_empty() || cars.is_empty() || cars.contains(&"") {
            continue;
        }
        if result.get(id).is_none_or(|(old, _)| *old < time.as_second()) {
            result.insert(id.to_owned(), (time.as_second(), cars.join("-")));
        }
    }
    result
}

pub(super) fn vehicle_id(consists: &Consists, train: &str, event: i64) -> String {
    // MARTA retains old positions for train numbers that can be reassigned.
    match consists.get(train) {
        Some((time, cars)) if event.abs_diff(*time) <= 300 => format!("{train}:({cars})"),
        _ => train.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fresh_matching_consists_are_used() {
        let time = "2026-12-15T14:10:35.000Z";
        let event = time.parse::<Timestamp>().unwrap().as_second();
        let data = parse(serde_json::json!({"data":{"vehiclePositions":[
            {"vehicleId":"101","eventTime":time,"consist":["299","300","190","189"]},
            {"vehicleId":"101","eventTime":"2026-12-15T14:10:00Z","consist":["001"]},
            {"vehicleId":"102","eventTime":time,"consist":null},
            {"vehicleId":"103","eventTime":time,"consist":[]}
        ]}}));
        assert_eq!(vehicle_id(&data, "101", event), "101:(299-300-190-189)");
        assert_eq!(vehicle_id(&data, "101", event + 301), "101");
        assert_eq!(vehicle_id(&data, "102", event), "102");
        assert_eq!(vehicle_id(&data, "103", event), "103");
        assert!(parse(serde_json::json!({"data":null})).is_empty());
    }
}
