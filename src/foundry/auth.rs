//! Authentification Foundry : détection de génération (/api/status), session
//! (GET /join), login (POST /join). Supporte les hostnames à préfixe de route
//! (« rpg.example.com/star-wars ») et le binding v13 (query) / v14 (cookie).

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub struct Credential {
    #[serde(rename = "_id")]
    pub id: String,
    pub hostname: String,
    pub userid: String,
    pub password: String,
}

pub fn parse_credentials(json: &str) -> Result<Vec<Credential>> {
    serde_json::from_str(json).context("FOUNDRY_CREDENTIALS_JSON invalide (tableau attendu)")
}

/// « host/prefixe » → (host, "/prefixe") — préfixe éventuellement vide.
/// Un schéma explicite (`http://…`) est toléré et retiré ici : c'est
/// `scheme_of` qui décide du protocole.
pub fn split_host(hostname: &str) -> (String, String) {
    let h = hostname
        .strip_prefix("https://")
        .or_else(|| hostname.strip_prefix("http://"))
        .unwrap_or(hostname);
    match h.find('/') {
        None => (h.to_string(), String::new()),
        Some(i) => (h[..i].to_string(), h[i..].trim_end_matches('/').to_string()),
    }
}

/// HTTPS par défaut. En clair uniquement si le hostname le demande
/// explicitement (`http://…`) ou vise la machine locale — un Foundry de
/// développement en conteneur n'a pas de certificat.
pub fn is_plain_http(hostname: &str) -> bool {
    if hostname.starts_with("http://") {
        return true;
    }
    if hostname.starts_with("https://") {
        return false;
    }
    let (host, _) = split_host(hostname);
    let name = host.split(':').next().unwrap_or_default();
    matches!(
        name,
        "localhost" | "127.0.0.1" | "::1" | "host.docker.internal"
    )
}

/// ("http"/"https", "ws"/"wss") pour ce hostname.
pub fn schemes(hostname: &str) -> (&'static str, &'static str) {
    if is_plain_http(hostname) {
        ("http", "ws")
    } else {
        ("https", "wss")
    }
}

/// Génération majeure via GET /api/status (public). None si indéterminable.
pub async fn detect_generation(http: &reqwest::Client, hostname: &str) -> Option<u32> {
    let (host, base) = split_host(hostname);
    let (http_s, _) = schemes(hostname);
    let url = format!("{http_s}://{host}{base}/api/status");
    let body: Value = http.get(&url).send().await.ok()?.json().await.ok()?;
    if let Some(g) = body.pointer("/release/generation").and_then(Value::as_u64) {
        return Some(g as u32);
    }
    let version = body.get("version")?.as_str()?;
    version.split('.').next()?.parse().ok()
}

/// Id de session posé par un `Set-Cookie: session=…`, s'il y en a un.
fn session_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|c| c.to_str().ok()?.strip_prefix("session=")?.split(';').next())
        .find(|sid| !sid.is_empty())
        .map(str::to_string)
}

/// GET /join : récupère (ou génère) l'id de session depuis le cookie.
pub async fn get_session(http: &reqwest::Client, hostname: &str) -> Result<String> {
    let (host, base) = split_host(hostname);
    let (http_s, _) = schemes(hostname);
    let url = format!("{http_s}://{host}{base}/join");
    let resp = http.get(&url).send().await.context("GET /join")?;
    if let Some(sid) = session_cookie(resp.headers()) {
        return Ok(sid);
    }
    // pas de cookie : session aléatoire 24 hex, comme le client TS
    let sid: String = (0..24)
        .map(|_| char::from_digit(rand::random::<u32>() % 16, 16).unwrap())
        .collect();
    Ok(sid)
}

/// Corps du POST /join. v14 (build 368) ne lit plus que `userId` et répond
/// 401 JOIN.ErrorUserDoesNotExist à `userid` seul ; v13 lit `userid` — on
/// envoie les deux, chaque génération ignore celui qu'elle ne connaît pas.
fn join_payload(cred: &Credential) -> Value {
    serde_json::json!({
        "action": "join",
        "userid": cred.userid,
        "userId": cred.userid,
        "password": cred.password,
    })
}

/// POST /join : authentifie la session sur le compte donné et renvoie l'id de
/// session à utiliser ensuite. v14 build 371 en délivre un nouveau au login :
/// l'ancien n'est plus lié à aucun utilisateur.
pub async fn authenticate(
    http: &reqwest::Client,
    hostname: &str,
    session_id: &str,
    cred: &Credential,
) -> Result<String> {
    let (host, base) = split_host(hostname);
    let (http_s, _) = schemes(hostname);
    let url = format!("{http_s}://{host}{base}/join");
    let resp = http
        .post(&url)
        .header(reqwest::header::COOKIE, format!("session={session_id}"))
        // v14 build 368 répond un 400 générique à un POST /join sans Origin
        .header(reqwest::header::ORIGIN, format!("{http_s}://{host}"))
        .json(&join_payload(cred))
        .send()
        .await
        .context("POST /join")?;
    let status = resp.status();
    let renewed = session_cookie(resp.headers());
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let ok = status.is_success() && body.get("status").and_then(Value::as_str) == Some("success");
    if !ok {
        bail!("authentification refusée ({status}) : {body}");
    }
    Ok(renewed.unwrap_or_else(|| session_id.to_string()))
}

/// URL WebSocket selon la génération : v13 = session en query, v14 = cookie,
/// inconnue = les deux (stratégie compat, sans risque).
pub fn socket_url_and_cookie(
    hostname: &str,
    session_id: &str,
    generation: Option<u32>,
) -> (String, Option<String>) {
    let (host, base) = split_host(hostname);
    let (_, ws) = schemes(hostname);
    let transport = "EIO=4&transport=websocket";
    match generation {
        Some(g) if g >= 14 => (
            format!("{ws}://{host}{base}/socket.io/?{transport}"),
            Some(format!("session={session_id}")),
        ),
        Some(_) => (
            format!("{ws}://{host}{base}/socket.io/?session={session_id}&{transport}"),
            None,
        ),
        None => (
            format!("{ws}://{host}{base}/socket.io/?session={session_id}&{transport}"),
            Some(format!("session={session_id}")),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Faux Foundry : répond à un seul POST /join avec les en-têtes donnés.
    async fn login_against(extra_headers: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let body = r#"{"status":"success"}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.ends_with(b"}") {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "requête incomplète");
                request.extend_from_slice(&buf[..n]);
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        let cred = Credential {
            id: "t".into(),
            hostname: host.clone(),
            userid: "u1".into(),
            password: "p".into(),
        };
        authenticate(&reqwest::Client::new(), &host, "ancienne", &cred)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn session_renouvelee_au_login() {
        // v14 build 371 : nouvel id délivré par POST /join
        let sid = login_against("set-cookie: session=nouvelle; Path=/; HttpOnly\r\n").await;
        assert_eq!(sid, "nouvelle");
        // builds précédents : pas de nouveau cookie, l'id initial reste valable
        assert_eq!(login_against("").await, "ancienne");
    }

    #[test]
    fn join_payload_v13_et_v14() {
        let cred = Credential {
            id: "c".into(),
            hostname: "rpg.example.com".into(),
            userid: "u1".into(),
            password: "pw".into(),
        };
        let p = join_payload(&cred);
        assert_eq!(p["action"], "join");
        assert_eq!(p["userid"], "u1"); // v13
        assert_eq!(p["userId"], "u1"); // v14
        assert_eq!(p["password"], "pw");
    }

    #[test]
    fn split_host_prefixe() {
        assert_eq!(
            split_host("rpg.example.com"),
            ("rpg.example.com".into(), "".into())
        );
        assert_eq!(
            split_host("rpg.example.com/star-wars/"),
            ("rpg.example.com".into(), "/star-wars".into())
        );
    }

    #[test]
    fn schema_http_pour_le_local() {
        // distant : HTTPS, toujours
        assert_eq!(schemes("rpg.example.com/sw"), ("https", "wss"));
        // local (conteneur de dev) : en clair, port conservé
        assert_eq!(schemes("localhost:30000"), ("http", "ws"));
        assert_eq!(schemes("127.0.0.1:30000"), ("http", "ws"));
        assert_eq!(
            split_host("localhost:30000"),
            ("localhost:30000".into(), "".into())
        );
        // schéma explicite : il commande, et disparaît du host
        assert_eq!(schemes("http://foundry.lan:30000"), ("http", "ws"));
        assert_eq!(schemes("https://localhost:30000"), ("https", "wss"));
        assert_eq!(
            split_host("http://foundry.lan:30000/sw"),
            ("foundry.lan:30000".into(), "/sw".into())
        );
        let (u, _) = socket_url_and_cookie("localhost:30000", "S", Some(13));
        assert!(u.starts_with("ws://localhost:30000/socket.io/"));
    }

    #[test]
    fn binding_par_generation() {
        let (u13, c13) = socket_url_and_cookie("h/sw", "S", Some(13));
        assert!(u13.contains("session=S") && c13.is_none());
        let (u14, c14) = socket_url_and_cookie("h/sw", "S", Some(14));
        assert!(!u14.contains("session=S") && c14.as_deref() == Some("session=S"));
        let (uu, cu) = socket_url_and_cookie("h", "S", None);
        assert!(uu.contains("session=S") && cu.is_some());
        assert!(u13.starts_with("wss://h/sw/socket.io/"));
    }
}
