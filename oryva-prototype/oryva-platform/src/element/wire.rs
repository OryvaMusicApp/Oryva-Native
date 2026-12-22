use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use rand::{RngCore, rngs::OsRng};
use rmpv::Value;
use rsa::{
    Oaep, RsaPrivateKey, RsaPublicKey,
    pkcs8::{DecodePublicKey, EncodePublicKey, LineEnding},
};
use serde_json::{Value as Json, json};
use sha2::Sha256;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use zeroize::Zeroizing;

const ENDPOINT: &str = "wss://ws.elemsocial.com/user_api";
const LIMIT: Duration = Duration::from_secs(12);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Error = Box<dyn std::error::Error + Send + Sync>;
type Reply = Result<Value, &'static str>;

struct Wire {
    socket: Socket,
    incoming: Zeroizing<[u8; 32]>,
    outgoing: Zeroizing<[u8; 32]>,
}

fn encrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut iv = [0; 16];
    OsRng.fill_bytes(&mut iv);
    let mut packet = iv.to_vec();
    packet.extend(
        cbc::Encryptor::<aes::Aes256>::new_from_slices(key, &iv)
            .map_err(|_| "AES key")?
            .encrypt_padded_vec_mut::<Pkcs7>(data),
    );
    Ok(packet)
}

fn decrypt(key: &[u8], packet: &[u8]) -> Result<Value, Error> {
    let (iv, body) = packet.split_at_checked(16).ok_or("short frame")?;
    let message = cbc::Decryptor::<aes::Aes256>::new_from_slices(key, iv)
        .map_err(|_| "AES key")?
        .decrypt_padded_vec_mut::<Pkcs7>(body)
        .map_err(|_| "frame")?;
    Ok(rmp_serde::from_slice(&message)?)
}

async fn next(socket: &mut Socket) -> Result<Message, Error> {
    loop {
        match socket.next().await.ok_or("closed")?? {
            Message::Close(_) => return Err("closed".into()),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => return Ok(other),
        }
    }
}

impl Wire {
    async fn authorize(&mut self, key: &str, avatar: &mut String) -> Result<bool, Error> {
        let mut request = json!({"type":"authorization","action":"connect","S_KEY":key});
        let reply = self.call(&mut request).await?;
        if reply["status"].as_str() != Some("success") { return Ok(false); }
        *avatar = super::artwork(&reply["accountData"]["avatar"]);
        Ok(true)
    }

    async fn open() -> Result<Self, Error> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(8 << 20))
            .max_frame_size(Some(8 << 20));
        let (mut socket, _) =
            tokio_tungstenite::connect_async_with_config(ENDPOINT, Some(config), true).await?;
        let private = RsaPrivateKey::new(&mut OsRng, 2048)?;
        let key = private.to_public_key().to_public_key_pem(LineEnding::LF)?;
        socket
            .send(Message::text(
                json!({"type":"key_exchange","key":key}).to_string(),
            ))
            .await?;
        let handshake: Json = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
        if handshake["type"] != "key_exchange" {
            return Err("handshake".into());
        }
        let peer = RsaPublicKey::from_public_key_pem(handshake["key"].as_str().ok_or("key")?)?;
        let mut incoming = Zeroizing::new([0; 32]);
        OsRng.fill_bytes(&mut *incoming);
        let data =
            rmp_serde::to_vec_named(&json!({"type":"aes_key","key":STANDARD.encode(&*incoming)}))?;
        socket
            .send(Message::binary(peer.encrypt(
                &mut OsRng,
                Oaep::new::<Sha256>(),
                &data,
            )?))
            .await?;
        let frame = next(&mut socket).await?;
        let answer: Json = rmp_serde::from_slice(&private.decrypt_blinded(
            &mut OsRng,
            Oaep::new::<Sha256>(),
            &frame.into_data(),
        )?)?;
        if answer["type"] != "aes_key" {
            return Err("key exchange".into());
        }
        let outgoing = Zeroizing::new(
            STANDARD
                .decode(answer["key"].as_str().ok_or("key")?)?
                .try_into()
                .map_err(|_| "key size")?,
        );
        Ok(Self {
            socket,
            incoming,
            outgoing,
        })
    }

    async fn call(&mut self, data: &mut Json) -> Result<Value, Error> {
        let ray = format!("{:032x}", rand::random::<u128>());
        data["ray_id"] = json!(ray);
        let packed = Zeroizing::new(rmp_serde::to_vec_named(data)?);
        self.socket
            .send(Message::binary(encrypt(&*self.outgoing, &packed)?))
            .await?;
        loop {
            let frame = next(&mut self.socket).await?;
            let reply = decrypt(&*self.incoming, &frame.into_data())?;
            if matches_ray(&reply, &ray) {
                return Ok(reply);
            }
        }
    }
}

fn matches_ray(reply: &Value, ray: &str) -> bool {
    reply["ray_id"].as_str() == Some(ray)
}

struct Job {
    request: Json,
    result: mpsc::SyncSender<Reply>,
    cancel: tokio::sync::oneshot::Receiver<()>,
}

pub(super) struct Client {
    queue: tokio::sync::mpsc::Sender<Job>,
    pub active: Arc<AtomicBool>,
}

const OFFLINE: &str = "Element unavailable";
pub(super) const AUTH: &str = "Not signed in";

struct Connection {
    avatar: String,
    wire: Option<Wire>,
    session: Option<Zeroizing<String>>,
}

impl Connection {
    async fn close(&mut self) {
        if let Some(mut wire) = self.wire.take() {
            let _ = timeout(Duration::from_secs(1), wire.socket.close(None)).await;
        }
    }

    async fn execute<F, Fut>(
        &mut self,
        request: &mut Json,
        connect: &F,
        login: bool,
    ) -> Result<Reply, Error>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Wire, Error>>,
    {
        if self.wire.is_none() {
            let mut wire = connect().await?;
            if let Some(key) = &self.session
                && !wire.authorize(key, &mut self.avatar).await?
            {
                return Ok(Err(AUTH));
            }
            self.wire = Some(wire);
        }
        // Local job: authorization already supplied the profile. Never forward
        // this action or the rest of accountData to another service.
        if request["action"] == "__avatar" {
            return Ok(Ok(Value::from(self.avatar.as_str())));
        }
        let wire = self.wire.as_mut().expect("connected above");
        if request["action"] == "logout"
            && let Some(key) = &self.session
        {
            request["S_KEY"] = json!(key.as_str());
        }
        let response = wire.call(request).await?;
        if login
            && response["status"].as_str() == Some("success")
            && let Some(key) = response["S_KEY"].as_str()
        {
            if !wire.authorize(key, &mut self.avatar).await? {
                return Ok(Err(AUTH));
            }
            self.session = Some(Zeroizing::new(key.to_owned()));
            return Ok(Ok(Value::from(key)));
        }
        if response["status"].as_u64() == Some(401)
            || response["message"]
                .as_str()
                .is_some_and(|s| s.contains("не вошли в аккаунт"))
        {
            return Ok(Err(AUTH));
        }
        Ok(Ok(response))
    }

    async fn run<F, Fut>(
        &mut self,
        mut jobs: tokio::sync::mpsc::Receiver<Job>,
        alive: Arc<AtomicBool>,
        connect: F,
    ) where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Wire, Error>>,
    {
        while alive.load(Ordering::Acquire) {
            let job = if self.wire.is_some() {
                match timeout(Duration::from_secs(60), jobs.recv()).await {
                    Ok(job) => job,
                    Err(_) => {
                        self.close().await;
                        continue;
                    }
                }
            } else {
                jobs.recv().await
            };
            let Some(mut job) = job else { break };
            if !matches!(
                job.cancel.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ) {
                continue;
            }
            let login = matches!(
                job.request["action"].as_str(),
                Some("auth/login" | "auth/verify_email")
            );
            let logout = job.request["action"] == "logout";
            let mut result = Err(OFFLINE);
            // Replaying a sign-in could create an extra session.
            for _ in 0..if login || logout { 1 } else { 2 } {
                if !alive.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    _ = &mut job.cancel => break,
                    attempt = timeout(LIMIT, self.execute(&mut job.request, &connect, login)) => match attempt {
                        Ok(Ok(reply)) => {result=reply; break}
                        _ => self.wire=None
                    }
                }
            }
            if result == Err(AUTH) || logout {
                alive.store(false, Ordering::Release)
            }
            let _ = job.result.send(result);
        }
        self.close().await;
    }
}

impl Client {
    pub fn new(saved: Option<Zeroizing<String>>) -> Result<Self, String> {
        Self::spawn(saved, Wire::open)
    }

    fn spawn<F, Fut>(saved: Option<Zeroizing<String>>, connect: F) -> Result<Self, String>
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Wire, Error>>,
    {
        let (queue, jobs) = tokio::sync::mpsc::channel::<Job>(24);
        let active = Arc::new(AtomicBool::new(true));
        let alive = active.clone();
        std::thread::Builder::new()
            .name("element-wss".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    alive.store(false, Ordering::Release);
                    return;
                };
                let mut connection = Connection {
                    avatar: String::new(),
                    wire: None,
                    session: saved,
                };
                runtime.block_on(connection.run(jobs, alive, connect));
            })
            .map_err(|_| OFFLINE)?;
        Ok(Self { queue, active })
    }

    pub fn logout(&self) {
        let (result, rx) = mpsc::sync_channel(1);
        let (_guard, cancel) = tokio::sync::oneshot::channel();
        let request = json!({"type":"authorization","action":"logout"});
        if self
            .queue
            .try_send(Job {
                request,
                result,
                cancel,
            })
            .is_ok()
        {
            let _ = rx.recv_timeout(LIMIT);
        }
    }

    // Called only by catalog, decoder or sign-in workers. Dropping the
    // cancellation sender wakes the socket task, even during a read.
    pub fn request(&self, request: Json, cancelled: impl Fn() -> bool) -> Result<Value, String> {
        if cancelled() {
            return Err("Cancelled".into());
        }
        self.submit(request)?.wait(cancelled)
    }

    pub fn submit(&self, request: Json) -> Result<Pending, String> {
        if !self.active.load(Ordering::Acquire) {
            return Err(AUTH.into());
        }
        let (result, rx) = mpsc::sync_channel(1);
        let (_guard, cancel) = tokio::sync::oneshot::channel();
        self.queue
            .try_send(Job {
                request,
                result,
                cancel,
            })
            .map_err(|_| OFFLINE)?;
        Ok(Pending {
            rx,
            _guard,
            active: self.active.clone(),
        })
    }
}

pub(super) struct Pending {
    rx: mpsc::Receiver<Reply>,
    _guard: tokio::sync::oneshot::Sender<()>,
    active: Arc<AtomicBool>,
}

impl Pending {
    pub fn wait(self, cancelled: impl Fn() -> bool) -> Result<Value, String> {
        let start = std::time::Instant::now();
        loop {
            if cancelled() {
                return Err("Cancelled".into());
            }
            match self.rx.recv_timeout(Duration::from_millis(40)) {
                _ if !self.active.load(Ordering::Acquire) => return Err(AUTH.into()),
                Ok(reply) => return reply.map_err(String::from),
                Err(mpsc::RecvTimeoutError::Timeout)
                    if start.elapsed() < Duration::from_secs(26) =>
                {
                    ()
                }
                _ => return Err(OFFLINE.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    async fn pair() -> Result<(Wire, Socket), Error> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (client, server) = tokio::try_join!(TcpStream::connect(addr), async {
            Ok(listener.accept().await?.0)
        })?;
        use tokio_tungstenite::tungstenite::protocol::Role;
        let socket =
            Socket::from_raw_socket(MaybeTlsStream::Plain(client), Role::Client, None).await;
        let peer = Socket::from_raw_socket(MaybeTlsStream::Plain(server), Role::Server, None).await;
        Ok((
            Wire {
                socket,
                incoming: Zeroizing::new([1; 32]),
                outgoing: Zeroizing::new([2; 32]),
            },
            peer,
        ))
    }

    async fn receive(peer: &mut Socket) -> Value {
        decrypt(&[2; 32], &next(peer).await.unwrap().into_data()).unwrap()
    }
    async fn answer(peer: &mut Socket, request: &Value, status: &str) {
        let reply = json!({"status":status,"ray_id":request["ray_id"].as_str()});
        let packed = rmp_serde::to_vec_named(&reply).unwrap();
        peer.send(Message::binary(encrypt(&[1; 32], &packed).unwrap()))
            .await
            .unwrap();
    }

    #[test]
    fn reconnect_restores_session_and_retries_same_offset() {
        let opens = Arc::new(AtomicUsize::new(0));
        let count = opens.clone();
        let client = Client::spawn(Some(Zeroizing::new("fixture".into())), move || {
            let attempt = count.fetch_add(1, Ordering::Relaxed);
            async move {
                let (wire, mut peer) = pair().await?;
                tokio::spawn(async move {
                    let auth = receive(&mut peer).await;
                    assert_eq!(auth["action"].as_str(), Some("connect"));
                    answer(&mut peer, &auth, "success").await;
                    let request = receive(&mut peer).await;
                    assert_eq!(request["payload"]["offset"].as_u64(), Some(524288));
                    if attempt == 0 {
                        return;
                    }
                    answer(&mut peer, &auth, "stale").await;
                    answer(&mut peer, &request, "success").await;
                    let next = receive(&mut peer).await;
                    answer(&mut peer, &next, "success").await;
                });
                Ok(wire)
            }
        })
        .unwrap();
        let request =
            json!({"type":"storage","action":"download","payload":{"offset":524288,"file_id":1}});
        for _ in 0..2 {
            let response = client.request(request.clone(), || false).unwrap();
            assert_eq!(response["status"].as_str(), Some("success"));
        }
        assert_eq!(opens.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn expired_grant_stops_before_query() {
        let client = Client::spawn(Some(Zeroizing::new("fixture".into())), || async {
            let (wire, mut peer) = pair().await?;
            tokio::spawn(async move {
                let req = receive(&mut peer).await;
                answer(&mut peer, &req, "error").await;
            });
            Ok(wire)
        })
        .unwrap();
        assert_eq!(
            client
                .request(json!({"action":"search"}), || false)
                .unwrap_err(),
            AUTH
        );
        assert!(!client.active.load(Ordering::Acquire));
    }

    #[test]
    fn unavailable_server_has_bounded_attempts_and_cancelled_search_never_connects() {
        let opens = Arc::new(AtomicUsize::new(0));
        let count = opens.clone();
        let client = Client::spawn(None, move || {
            count.fetch_add(1, Ordering::Relaxed);
            async { Err("offline".into()) }
        })
        .unwrap();
        let request = json!({"action":"search"});
        assert!(client.request(request.clone(), || true).is_err());
        assert_eq!(opens.load(Ordering::Relaxed), 0);
        assert_eq!(client.request(request, || false).unwrap_err(), OFFLINE);
        assert_eq!(opens.load(Ordering::Relaxed), 2);
    }
    #[test]
    fn encrypted_catalog_to_original_file() {
        use super::super::Element;
        use sha2::Digest;
        let provider = Element::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let client=Client::spawn(Some(Zeroizing::new("fixture".into())),move ||{
            let count=count.clone();
            async move {
                let (wire,mut peer)=pair().await?;
                tokio::spawn(async move {
                    for action in ["connect","search","load_song","get_file_data","download","music/get_tracks","search"] {
                        let req=receive(&mut peer).await;
                        assert_eq!(req["action"].as_str(),Some(action));
                        count.fetch_add(1,Ordering::Relaxed);
                        let mut reply=match action {
                            "connect"=>json!({"status":"success"}),
                            "music/get_tracks"=>{
                                assert_eq!(req["payload"]["type"].as_str(),Some("favorites"));
                                json!({"status":"success","songs":[{"id":15,"title":"One","artists":["Alpha"],"duration":91611},
                                    {"id":15,"title":"One","artists":["Alpha"]},{"id":9,"title":"Test","artist":"Alpha"}]})
                            },
                            "search" if req["value"].as_str()==Some("alpha")=>{
                                json!({"status":"success","results":[{"type":"song","id":9,"title":"Test","artists":[{"name":"Alpha"}]},
                                    {"type":"song","id":10,"title":"Alpha","artists":["Alphabet"]}]})
                            },
                            "search"=>{
                                assert_eq!(req["value"].as_str(),Some("Test"));
                                assert_eq!(req["category"].as_str(),Some("music"));
                                json!({"status":"success","results":[{"type":"song","id":9,"title":"Test","artist":"Alpha"}]})
                            },
                            "load_song"=>{
                                assert_eq!(req["song_id"].as_u64(),Some(9));
                                json!({"status":"success","song":{"id":9,"title":"Test","artist":"Alpha","original_file":11}})
                            }
                            "get_file_data"=>{
                                assert_eq!(req["payload"]["file_id"].as_u64(),Some(11));
                                json!({"status":200,"file_data":{"id":11,"size":4,"hash_sha256":format!("{:x}",Sha256::digest(b"test"))}})
                            },
                            _=>{
                                assert_eq!(req["payload"]["offset"].as_u64(),Some(0));
                                json!({"status":200,"file_id":11,"offset":0})
                            }
                        };
                        reply["ray_id"]=json!(req["ray_id"].as_str());
                        let mut value=rmpv::ext::to_value(reply).unwrap();
                        if action=="download" && let Value::Map(map)=&mut value {
                            map.push(("buffer".into(),Value::Binary(b"test".to_vec())));
                        }
                        let packed=rmp_serde::to_vec(&value).unwrap();
                        peer.send(Message::binary(encrypt(&[1;32],&packed).unwrap())).await.unwrap();
                    }
                });
                Ok(wire)
            }
        }).unwrap();
        provider.state.lock().unwrap().client = Some(Arc::new(client));
        let tracks = provider.search("Test", provider.revision()).unwrap();
        assert_eq!(tracks[0].id, "el:9");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        let file = provider.audio(9, &AtomicBool::new(false), true).unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), b"test");
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        assert_eq!(provider.cached(9).unwrap().file_id, 11);
        let favorites = provider.favorites(|| false).unwrap();
        assert_eq!(
            favorites.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["el:15", "el:9"]
        );
        assert_eq!(favorites[0].duration_ms, 91611.);
        let artist = provider
            .artist_tracks("Alpha", "", provider.epoch())
            .unwrap();
        assert_eq!(artist.len(), 1);
        assert_eq!(artist[0].id, "el:9");
        provider.reset();
        assert!(provider.cached(9).is_none());
    }

    #[test]
    fn encrypted_messagepack_and_rays() {
        let msg = rmp_serde::to_vec_named(&json!({"ray_id":"two","status":200})).unwrap();
        let key = [42; 32];
        let frame = encrypt(&key, &msg).unwrap();
        let reply = decrypt(&key, &frame).unwrap();
        assert!(matches_ray(&reply, "two"));
        assert!(!matches_ray(&reply, "one"));
        assert!(decrypt(&key, &frame[..9]).is_err());
    }
    #[test]
    #[ignore = "live Element WSS handshake, no credentials"]
    fn live_handshake() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let started=std::time::Instant::now();
            let mut wire=timeout(Duration::from_secs(30),Wire::open()).await.unwrap().unwrap();
            let handshake=started.elapsed();
            let start=std::time::Instant::now();
            let reply=timeout(LIMIT,wire.call(&mut json!({"type":"social","action":"search","category":"music","value":"Oryva"}))).await.unwrap().unwrap();
            eprintln!("Element WSS handshake={handshake:?} unauthenticated search denial={:?}",start.elapsed());
            assert_eq!(reply["status"].as_str(),Some("error"));
            let _=wire.socket.close(None).await;
        });
    }
}
