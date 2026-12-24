use actix_msgpack::MsgPackResponseBuilder;
use actix_web::{get, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};

use crate::{studio, util};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReflectionRequest {
	/// The version of the Studio that is asking.
	#[serde(default)]
	studio_version: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReflectionResponse<'a> {
	version: &'a [u32; 4],
	api_dump: &'a str,
}

#[get("/reflection")]
pub(crate) async fn main(request: web::Query<ReflectionRequest>) -> impl Responder {
	let studio_version = request
		.into_inner()
		.studio_version
		.and_then(|version| studio::parse_version(&version).ok())
		.map(|(_, components)| components);
	// A Studio build Carbon has not seen yet exports its API first.
	match web::block(move || util::studio_api(studio_version)).await {
		Ok(api) => HttpResponse::Ok().msgpack(ReflectionResponse {
			version: &api.version,
			api_dump: &api.dump,
		}),
		Err(error) => HttpResponse::InternalServerError().body(error.to_string()),
	}
}
