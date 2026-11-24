//! `endpoint.open {instance, name}` (docs/reference/api.md, *Endpoints*;
//! docs/architecture/daemon/client-server.md, *Endpoint streams*): the
//! instance and endpoint a local client asks for, the API error of each
//! refusal, and the splice its connection becomes once answered.

use std::io;
use std::net::Shutdown;

use serde_json::Value;

use super::api::{self, ApiError};
use super::endpoint::Stream;
use super::helper::EndpointError;
use crate::devsbd::mux::Conn;
use crate::endpoints::Endpoint;
use crate::state::State;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    /// An exact instance name or id, as `instances.attach`'s.
    instance: String,
    name: String,
    machine: Option<String>,
}

/// What an open reaches, from the instance's record.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    /// Its `state.toml` key.
    pub instance: String,
    pub container: String,
    pub endpoint: Endpoint,
}

/// `<name> of <instance>` from raw params, for `serve.log` lines that
/// must name a refused open whatever its params were.
pub fn describe(params: &Value) -> String {
    let field = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or("?").escape_debug().to_string();
    format!("{} of {}", field("name"), field("instance"))
}

/// The open's target in `state`, or its refusal.
pub fn resolve(params: Value, state: &State) -> Result<Target, ApiError> {
    let p: Params = api::parse(params)?;
    if p.machine.is_some() {
        return Err(ApiError::unsupported(format!("endpoints on a machine: {}", crate::NOT_SUPPORTED_YET)));
    }
    if p.instance.is_empty() {
        return Err(ApiError::invalid("`instance` is empty"));
    }
    if p.name.is_empty() {
        return Err(ApiError::invalid("`name` is empty"));
    }
    let found = state.instances.get_key_value(&p.instance).or_else(|| state.instances.iter().find(|(_, i)| i.instance_id == p.instance));
    let Some((key, instance)) = found else {
        return Err(ApiError::not_found(format!("no instance `{}`", p.instance)));
    };
    let Some(endpoint) = instance.endpoints.iter().find(|e| e.name == p.name) else {
        let declared = match instance.endpoints.as_slice() {
            [] => "it declares none".to_string(),
            all => format!("it declares {}", all.iter().map(|e| format!("`{}`", e.name)).collect::<Vec<_>>().join(", ")),
        };
        return Err(ApiError::no_endpoint(format!("`{key}` has no endpoint `{}`: {declared}", p.name.escape_debug())));
    };
    Ok(Target { instance: key.clone(), container: instance.container.clone(), endpoint: endpoint.clone() })
}

/// The API error a failed `HelperClient::open_endpoint` answers.
pub fn refusal(target: &Target, e: &EndpointError) -> ApiError {
    match e {
        EndpointError::NoBridge(_) => ApiError::not_running(format!("`{}` isn't running: {e}", target.instance)),
        EndpointError::Unsupported(_) => ApiError::unsupported(e.to_string()),
        EndpointError::Refused(_) | EndpointError::Io(_) => {
            ApiError::failed(format!("endpoint `{}` of `{}`: {e}", target.endpoint.name, target.instance))
        }
    }
}

/// Copy `client` and `endpoint` both ways until both directions end; the
/// calling thread is one of them, so it's counted while the stream lasts.
/// Each side's EOF reaches the other as a half-close; a failed read or
/// write (a side gone) shuts both sockets, which ends the other direction.
pub fn splice(client: Stream, endpoint: Conn) {
    let (Ok(client2), Ok(endpoint2)) = (client.try_clone(), endpoint.try_clone()) else { return };
    let back = std::thread::Builder::new().name("serve-endpoint-down".into()).spawn(move || {
        match io::copy(&mut &endpoint2, &mut &client2) {
            Ok(_) => {
                let _ = client2.shutdown(Shutdown::Write);
            }
            Err(_) => cut(&client2, &endpoint2),
        }
    });
    let Ok(back) = back else {
        cut(&client, &endpoint);
        return;
    };
    match io::copy(&mut &client, &mut &endpoint) {
        Ok(_) => {
            let _ = endpoint.shutdown(Shutdown::Write);
        }
        Err(_) => cut(&client, &endpoint),
    }
    let _ = back.join();
}

fn cut(client: &Stream, endpoint: &Conn) {
    let _ = client.shutdown(Shutdown::Both);
    let _ = endpoint.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    fn state() -> State {
        toml::from_str(
            "[instance.web]\nsandbox = \"web\"\ncontainer = \"devsandbox-web\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\ninstance_id = \"id-web\"\n\
             [[instance.web.endpoints]]\nname = \"other\"\nsocket = \"/run/other.sock\"\n\
             [[instance.web.endpoints]]\nname = \"zidane\"\nsocket = \"/run/zidane.sock\"\n\
             [instance.bare]\nsandbox = \"web\"\ncontainer = \"devsandbox-bare\"\nfolder = \"/w\"\nworkspace = \"/w\"\n\
             created_unix = 1\n",
        )
        .unwrap()
    }

    fn code(params: Value) -> &'static str {
        resolve(params, &state()).unwrap_err().code
    }

    #[test]
    fn an_instance_by_name_or_id_resolves_to_its_container_and_socket() {
        let want = Target {
            instance: "web".into(),
            container: "devsandbox-web".into(),
            endpoint: Endpoint { name: "zidane".into(), socket: "/run/zidane.sock".into() },
        };
        assert_eq!(resolve(json!({"instance": "web", "name": "zidane"}), &state()).unwrap(), want);
        assert_eq!(resolve(json!({"instance": "id-web", "name": "zidane"}), &state()).unwrap(), want);
    }

    #[test]
    fn the_npm_typings_match_the_params() {
        use crate::serve::dts::{assert_matches, prop_type};
        let params = json!({"instance": "web", "name": "zidane"});
        assert_matches("EndpointOpenParams", &params);
        assert!(resolve(params, &state()).is_ok());
        let ty = prop_type("ApiMethods", "endpoint.open").expect("ApiMethods lacks `endpoint.open`");
        assert!(ty.contains("EndpointOpenParams") && ty.contains("OkResult"), "{ty}");
    }

    #[test]
    fn refusals_have_their_codes() {
        assert_eq!(code(json!({"instance": "nope", "name": "zidane"})), "not-found");
        assert_eq!(code(json!({"instance": "web"})), "invalid");
        assert_eq!(code(json!({"instance": "", "name": "zidane"})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": ""})), "invalid");
        assert_eq!(code(json!({"instance": "web", "name": "zidane", "extra": 1})), "invalid");
        let on_machine = resolve(json!({"instance": "web", "name": "zidane", "machine": "box"}), &state()).unwrap_err();
        assert_eq!(on_machine.code, "unsupported");
        assert!(on_machine.message.contains(crate::NOT_SUPPORTED_YET), "{}", on_machine.message);

        let missing = resolve(json!({"instance": "web", "name": "nope"}), &state()).unwrap_err();
        assert_eq!(missing.code, "no-endpoint");
        assert!(missing.message.contains("it declares `other`, `zidane`"), "{}", missing.message);
        let none = resolve(json!({"instance": "bare", "name": "zidane"}), &state()).unwrap_err();
        assert_eq!((none.code, none.message.contains("it declares none")), ("no-endpoint", true), "{}", none.message);
    }

    #[test]
    fn helper_failures_map_to_codes() {
        let target = resolve(json!({"instance": "web", "name": "zidane"}), &state()).unwrap();
        let of = |e: EndpointError| refusal(&target, &e).code;
        assert_eq!(of(EndpointError::NoBridge("devsandbox-web".into())), "not-running");
        assert_eq!(of(EndpointError::Unsupported("devsandbox-web".into())), "unsupported");
        assert_eq!(of(EndpointError::Refused("no such socket".into())), "failed");
        assert_eq!(of(EndpointError::Io(io::Error::other("x"))), "failed");
        let why = refusal(&target, &EndpointError::Refused("no such socket (/run/zidane.sock)".into())).message;
        assert_eq!(why, "endpoint `zidane` of `web`: no such socket (/run/zidane.sock)");
    }

    #[test]
    fn describe_names_whatever_was_sent() {
        assert_eq!(describe(&json!({"instance": "web", "name": "zidane"})), "zidane of web");
        assert_eq!(describe(&json!({"instance": 3})), "? of ?");
        assert_eq!(describe(&json!({"instance": "a\nb", "name": "z"})), "z of a\\nb");
    }

    /// Bytes go both ways, each EOF arrives as a half-close, and the
    /// splice returns once both directions are done.
    #[test]
    fn a_splice_passes_bytes_and_half_closes_both_ways() {
        let (client, client_far) = Stream::pair().unwrap();
        let (endpoint, endpoint_far) = Stream::pair().unwrap();
        let splice = std::thread::spawn(move || splice(client_far, endpoint.into()));
        (&client).write_all(b"up").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        (&endpoint_far).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"up");
        (&endpoint_far).write_all(b"down").unwrap();
        drop(endpoint_far);
        let mut got = Vec::new();
        (&client).read_to_end(&mut got).unwrap();
        assert_eq!(got, b"down");
        splice.join().unwrap();
    }

    /// A side that's gone (a write fails) ends the other direction too.
    #[test]
    fn a_gone_side_cuts_both() {
        let (client, client_far) = Stream::pair().unwrap();
        let (endpoint, endpoint_far) = Stream::pair().unwrap();
        let splice = std::thread::spawn(move || splice(client_far, endpoint.into()));
        drop(endpoint_far);
        // The first write may still be buffered; a later one fails.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (&client).write_all(b"x").is_ok() {
            assert!(std::time::Instant::now() < deadline, "writes never failed");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        splice.join().unwrap();
    }
}
