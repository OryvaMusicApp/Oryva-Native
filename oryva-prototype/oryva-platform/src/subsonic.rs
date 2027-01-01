//! Optional private library. Credentials and private media never enter the public catalogue.
use crate::{KeyringAdapter, KeyringImpl, catalog::AudioFile, chart_match, remote_audio::RemoteAudio};
use oryva_core::{catalog::AlbumCredit, client_track::Track};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde_json::Value;
use std::{io::Read, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};
use zeroize::Zeroizing;

const SERVICE: &str = "oryva-native.opensubsonic.v1";
const FAILED: &str = "Music server unavailable";
const VAULT_ERROR: &str = "Check your system keyring.";
static VAULT: Mutex<()> = Mutex::new(());

struct Connection {
    base: Url,
    key: Zeroizing<String>,
    client: Client,
}

fn endpoint(address: &str) -> Result<Url, &'static str> {
    let url = Url::parse(address.trim()).map_err(|_| FAILED)?;
    if url.scheme() != "https" || url.host().is_none() || !url.username().is_empty()
        || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(FAILED);
    }
    Ok(url)
}

impl Connection {
    fn new(address: &str, key: &str) -> Result<Self, &'static str> {
        if key.is_empty() || key.len() > 1024 || key.chars().any(char::is_control) { return Err(FAILED); }
        let client = Client::builder().redirect(Policy::none()).timeout(Duration::from_secs(5))
            .build().map_err(|_| FAILED)?;
        Ok(Self { base: endpoint(address)?, key: Zeroizing::new(key.to_owned()), client })
    }

    fn url(&self, method: &str) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut().expect("HTTPS base").pop_if_empty().push("rest").push(method);
        url.query_pairs_mut().append_pair("v","1.16.1").append_pair("c","Oryva")
            .append_pair("f","json").append_pair("apiKey",self.key.as_str());
        url
    }

    fn read(&self, url: Url, limit: u64, budget: Duration) -> Result<Vec<u8>, &'static str> {
        if budget.is_zero() { return Err(FAILED); }
        let response = self.client.get(url).timeout(budget.min(Duration::from_secs(5))).send().map_err(|_| FAILED)?;
        match response.status().as_u16() {
            200 => (),
            429 => return Err("Music server: HTTP 429"),
            401 | 403 => return Err("Music server access denied"),
            _ => return Err(FAILED),
        }
        let mut bytes = Vec::new();
        response.take(limit+1).read_to_end(&mut bytes).map_err(|_| FAILED)?;
        if bytes.len() as u64 > limit { return Err(FAILED); }
        Ok(bytes)
    }

    fn json(&self, url: Url, budget: Duration) -> Result<Value, &'static str> {
        let data: Value = serde_json::from_slice(&self.read(url, 2 << 20, budget)?).map_err(|_| FAILED)?;
        if data["subsonic-response"]["status"] != "ok" { return Err(FAILED); }
        Ok(data)
    }

    fn search(&self, query: &str, budget: Duration) -> Result<Vec<Track>, &'static str> {
        let mut url = self.url("search3");
        url.query_pairs_mut().append_pair("query",query).append_pair("artistCount","0")
            .append_pair("albumCount","0").append_pair("songCount","30");
        let data = self.json(url, budget)?;
        Ok(data["subsonic-response"]["searchResult3"]["song"].as_array().into_iter()
            .flatten().take(30).filter_map(song).collect())
    }
}

fn song(row: &Value) -> Option<Track> {
    let id = row["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 256)?;
    if row["isDir"] == true || row["isVideo"] == true { return None; }
    Some(Track {
        id: format!("subsonic:{id}"), title: row["title"].as_str()?.into(),
        artists: row["artist"].as_str()?.into(), duration_ms: row["duration"].as_f64()? * 1000.,
        album: row["album"].as_str().map(|name| AlbumCredit {
            id: row["albumId"].as_str().unwrap_or_default().into(), title: name.into(),
        }),
        release_date: row["year"].as_u64().map(|year| year.to_string()),
        cover_url: row["coverArt"].as_str().map(|id| format!("subsonic:{id}")).unwrap_or_default(),
        ..Default::default()
    })
}

#[derive(Default)]
struct State {
    owner: String,
    revision: u64,
    connection: Option<Arc<Connection>>,
}

#[derive(Clone, Default)]
pub struct Server(Arc<Mutex<State>>);

impl Server {
    pub fn connected(&self) -> bool { self.0.lock().unwrap().connection.is_some() }
    pub fn belongs_to(&self, owner: &str) -> bool {
        !owner.is_empty() && self.0.lock().unwrap().owner == owner
    }
    pub fn revision(&self) -> u64 { self.0.lock().unwrap().revision }

    pub(crate) fn reset(&mut self) {
        {
            let mut state = self.0.lock().unwrap();
            state.revision += 1;
            state.connection = None;
            state.owner.clear();
        }
        *self = Self::default();
    }

    pub fn restore(&self, owner: String) {
        let revision = {
            let mut state = self.0.lock().unwrap();
            state.owner = owner.clone();
            state.revision += 1;
            state.connection = None;
            state.revision
        };
        let server = self.clone();
        std::thread::spawn(move || {
            let Ok(_guard) = VAULT.lock() else { return };
            let Ok(Some(value)) = KeyringImpl.get_password(SERVICE,&owner) else { return };
            let value = Zeroizing::new(value);
            let Some((address,key)) = value.split_once('\n') else { return };
            let Ok(connection) = Connection::new(address,key) else { return };
            let mut state = server.0.lock().unwrap();
            if state.revision == revision { state.connection = Some(Arc::new(connection)); }
        });
    }

    pub fn configure(&self, owner: &str, address: &str, key: &str) -> Result<(), &'static str> {
        let revision = self.revision();
        if !self.belongs_to(owner) { return Err(FAILED); }
        let next = if address.is_empty() && key.is_empty() { None } else {
            let connection = Connection::new(address,key)?;
            connection.json(connection.url("ping"), Duration::from_secs(5))?;
            Some(Arc::new(connection))
        };
        let _guard = VAULT.lock().map_err(|_| VAULT_ERROR)?;
        let mut state = self.0.lock().unwrap();
        if owner.is_empty() || state.owner != owner || revision != state.revision { return Err(FAILED); }
        state.revision += 1;
        let revision = state.revision;
        drop(state);
        if let Some(connection) = &next {
            let entry = Zeroizing::new(format!("{}\n{key}",connection.base));
            KeyringImpl.set_password(SERVICE,owner,&entry).map_err(|_| VAULT_ERROR)?;
        } else {
            KeyringImpl.delete_password(SERVICE,owner).map_err(|_| VAULT_ERROR)?;
        }
        let mut state = self.0.lock().unwrap();
        if state.revision != revision { return Err(FAILED); }
        state.connection = next;
        Ok(())
    }

    pub fn search(&self, query: &str) -> Result<Vec<Track>, &'static str> {
        let connection = self.0.lock().unwrap().connection.clone().ok_or(FAILED)?;
        connection.search(query, Duration::from_secs(5))
    }

    pub fn cover(&self, reference: &str) -> Result<Vec<u8>, &'static str> {
        let connection = self.0.lock().unwrap().connection.clone().ok_or(FAILED)?;
        let mut url = connection.url("getCoverArt");
        url.query_pairs_mut().append_pair("id",reference.strip_prefix("subsonic:").ok_or(FAILED)?)
            .append_pair("size","512");
        connection.read(url, 4 << 20, Duration::from_secs(5))
    }

    pub(crate) fn matching_audio(&self, source: &Track, cancel: &AtomicBool, deadline: Instant) -> Result<Option<AudioFile>, String> {
        let revision = self.revision();
        let Some(connection) = self.0.lock().unwrap().connection.clone() else { return Ok(None) };
        let stopped = || cancel.load(Ordering::Relaxed) || revision != self.revision() || Instant::now() >= deadline;
        if stopped() { return Ok(None); }
        let budget = deadline.saturating_duration_since(Instant::now()) / 2;
        let rows = match connection.search(&chart_match::playback_search_query(source), budget.min(Duration::from_secs(2))) {
            Ok(rows) => rows,
            Err(error) if error.contains("429") => return Err(error.into()),
            Err(_) => return Ok(None),
        };
        let Some(track) = chart_match::playback_candidates(source,rows).into_iter().next() else { return Ok(None) };
        if stopped() { return Ok(None); }
        let mut url = connection.url("stream");
        url.query_pairs_mut().append_pair("id",track.id.strip_prefix("subsonic:").ok_or(FAILED)?).append_pair("format","raw");
        let budget = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(4));
        let remote = match RemoteAudio::probe_with_timeout(connection.client.clone(), url, "Oryva", None, cancel, budget) {
            Ok(remote) => remote,
            Err(error) if error.contains("429") => return Err("Music server: HTTP 429".into()),
            Err(_) => return Ok(None),
        };
        if stopped() { return Ok(None); }
        // Some servers return a 200 XML/JSON error in place of a stream.
        let mut header = [0; 12];
        if remote.open(Arc::default()).read_exact(&mut header).is_err()
            || matches!(header.iter().copied().find(|b| !b.is_ascii_whitespace()), Some(b'<' | b'{'))
            || stopped() { return Ok(None); }
        // A provider label suffices for the UI; private IDs stay off diagnostics.
        AudioFile::streaming(remote,".audio").map(|file| Some(file.alternate("subsonic:private")))
    }
}

#[test]
fn private_server_rejects_embedded_secrets_and_keeps_raw_metadata() {
    for bad in ["http://server", "https://u:p@server", "https://server?token=bad", "file:///test"] {
        assert!(endpoint(bad).is_err());
    }
    let connection = Connection::new("https://example.invalid/music","example").unwrap();
    assert_eq!(connection.url("ping").path(),"/music/rest/ping");
    let t = song(&serde_json::json!({"id":"a","artist":"A","title":"Intro","duration":23,"album":"B","coverArt":"c"})).unwrap();
    assert_eq!(t.duration_ms,23000.);
    assert_eq!(t.cover_url,"subsonic:c");
    assert!(Server::default().search("Intro").is_err());
    let mut server = Server::default();
    server.0.lock().unwrap().owner = "a".into();
    let worker = server.clone();
    assert!(worker.belongs_to("a"));
    server.reset();
    assert!(!worker.belongs_to("a"));
    assert!(worker.configure("a", "", "").is_err());
}
