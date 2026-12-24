use actix_msgpack::MsgPack;
use actix_web::{post, web, web::Data, HttpResponse, Responder};
use log::trace;
use serde::Deserialize;
use std::sync::Arc;

use crate::core::{queue::StudioRoute, Core};

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Request {
	client_id: u32,
	name: String,
	#[serde(default)]
	studio_session_id: Option<String>,
	#[serde(default)]
	instance_id: Option<String>,
}

#[post("/subscribe")]
async fn main(request: MsgPack<Request>, core: Data<Arc<Core>>) -> impl Responder {
	trace!("Received request: subscribe");
	let request = request.0;
	if core.requires_hard_restart() {
		return HttpResponse::Conflict()
			.body("game.carbon.json changed; hard restart carbon serve before reconnecting Studio");
	}

	let studio_route = match (request.studio_session_id, request.instance_id) {
		(Some(studio_session_id), Some(instance_id)) => Some(StudioRoute {
			studio_session_id,
			instance_id,
		}),
		_ => None,
	};
	let core = Arc::clone(core.get_ref());
	// Checking whether an earlier Studio is gone waits for its process and plugin.
	let subscribed = web::block(move || core.subscribe_studio(request.client_id, &request.name, studio_route)).await;

	match subscribed {
		Ok(Ok(())) => HttpResponse::Ok().body("Subscribed successfully"),
		Ok(Err(_)) => HttpResponse::BadRequest().body("Already subscribed"),
		Err(error) => HttpResponse::InternalServerError().body(error.to_string()),
	}
}
