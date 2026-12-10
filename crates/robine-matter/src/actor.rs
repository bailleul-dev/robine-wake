//! The Matter thread: one rs-matter stack, one UDP socket, one dimmer.
//!
//! Everything runs on a single-threaded executor. While idle or driving the
//! dimmer, the transport, the mDNS resolver and the request loop are raced;
//! a pairing takes the place of the request loop for its duration.

use core::cell::{Cell, RefCell};
use core::future::Future;
use core::num::NonZeroU8;
use core::pin::pin;
use core::sync::atomic::{AtomicBool, Ordering};

use std::collections::HashMap;
use std::net::{SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use mdns_sd::{ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent};

use rs_matter::cert::gen::VALID_FOREVER;
use rs_matter::cert::{MAX_CERT_TLV_AND_ASN1_LEN, MAX_CERT_TLV_LEN};
use rs_matter::crypto::{
    default_crypto, CanonAeadKey, CanonPkcSecretKey, Crypto, Rng as _, SecretKey, SigningSecretKey,
};
use rs_matter::dm::clusters::adm_comm::{self, OpenCommissioningWindowRequestBuilder};
use rs_matter::dm::clusters::app::level_control::LevelControlClient as _;
use rs_matter::dm::clusters::app::on_off::OnOffClient as _;
use rs_matter::dm::clusters::basic_info::BasicInformationClient as _;
use rs_matter::dm::clusters::net_comm::{NetworkCommissioningClient as _, NetworkCommissioningStatusEnum};
use rs_matter::dm::clusters::noc::OperationalCredentialsClient as _;
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::dm::ROOT_ENDPOINT_ID;
use rs_matter::error::{Error, ErrorCode};
use rs_matter::im::invoke_cmd;
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::onboard::{CommissionHooks, CommissionOptions, CommissionStep, Commissioner};
use rs_matter::pairing::qr::QrPayload;
use rs_matter::sc::pase::spake2p::{Spake2P, Spake2pVerifierPassword, Spake2pVerifierStr};
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::tlv::{Nullable, OctetStr, TLVTag, TLVWrite as _};
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::mdns::{CommissionableFilter, DottedName, MdnsRemoteService};
use rs_matter::transport::network::{Address, IpAddr, NoNetwork};
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::utils::futures::{select, select3, Either, Either3};
use rs_matter::utils::storage::String as MatterString;
use rs_matter::utils::timers::{Duration, Timer};
use rs_matter::{BasicCommData, Matter};

use crate::store::{self, Stored};
use crate::{Device, Event, LevelCommand, Link, PairRequest, Pairing, Request, Shared, Transport, Wifi, SHARE_SECS};

const FABRIC_ID: u64 = 1;
const CONTROLLER_NODE_ID: u64 = 112_233;
const DEVICE_NODE_ID: u64 = 112_234;
/// A test vendor id: this controller is nobody's product.
const ADMIN_VENDOR_ID: u16 = 0xFFF1;

/// A command or a check that got no answer by then failed.
const ANSWER_SECS: u64 = 8;
/// A reachable dimmer is checked this often.
const CHECK_EVERY: StdDuration = StdDuration::from_secs(60);
/// An unreachable one, after this long, then longer.
const RETRY_AFTER: [StdDuration; 4] = [
    StdDuration::from_secs(2),
    StdDuration::from_secs(5),
    StdDuration::from_secs(15),
    StdDuration::from_secs(30),
];
/// mDNS is given this long before the last known address is tried.
const HINT_AFTER: StdDuration = StdDuration::from_secs(3);

/// How long the dimmer keeps its fail-safe armed: the whole commissioning,
/// Wi-Fi join included, must fit.
const FAIL_SAFE_SECS: u16 = 180;
const PASE_SECS: u64 = 60;
const WIFI_SECS: u64 = 60;
const CASE_SECS: u64 = 90;
/// How long a dimmer in pairing mode is looked for on the network.
const FIND_IP_SECS: u64 = 30;
/// The same, when Bluetooth LE comes next.
const FIND_IP_FIRST_SECS: u64 = 6;

/// Why a pairing failed: the code of the API, and what the stack said.
pub(crate) struct Failure {
    pub code: &'static str,
    pub detail: String,
}

impl Failure {
    pub fn new(code: &'static str) -> Failure {
        Failure { code, detail: String::new() }
    }

    pub fn of(code: &'static str, error: impl core::fmt::Debug) -> Failure {
        Failure { code, detail: format!("{error:?}") }
    }
}

/// The 11 digit setup code of a passcode and a discriminator.
pub(crate) fn manual_code(passcode: u32, discriminator: u16) -> String {
    let data = BasicCommData { password: passcode.to_le_bytes().into(), discriminator };
    data.compute_pretty_pairing_code().as_str().to_string()
}

/// The passcode and the discovery filter a setup code describes.
pub(crate) fn parse_setup_code(code: &str) -> Result<(u32, CommissionableFilter), Error> {
    let code = code.trim();
    if code.starts_with("MT:") {
        let mut buf = [0u8; 256];
        let payload = QrPayload::parse(code, &mut buf)?;
        Ok((payload.passcode(), CommissionableFilter::for_qr_code(&payload)))
    } else {
        let digits: String = code.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
        if !matches!(digits.len(), 11 | 21) || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ErrorCode::InvalidData.into());
        }
        let payload = QrPayload::parse_pairing_code(&digits)?;
        Ok((payload.passcode(), CommissionableFilter::for_pairing_code(&payload)))
    }
}

pub(crate) fn device_of(stored: &Stored) -> Device {
    Device {
        node_id: stored.node_id,
        endpoint: stored.endpoint,
        min_level: stored.min_level,
        max_level: stored.max_level,
        vendor_id: stored.vendor_id,
        product_id: stored.product_id,
    }
}

/// The dimmer in place: its fabric in the stack, and what the file holds.
pub(crate) struct Active {
    pub fab_idx: NonZeroU8,
    pub stored: Stored,
}

pub(crate) struct Ctx<'a, C> {
    pub matter: &'a Matter<'a>,
    pub crypto: &'a C,
    pub shared: &'a Shared,
    mdns: Option<ServiceDaemon>,
    operational: Option<mdns_sd::Receiver<ServiceEvent>>,
    /// Operational instances mDNS has seen, by the first label of their name.
    seen: RefCell<HashMap<String, SocketAddrV6>>,
    /// Where the dimmer last was, tried when mDNS does not answer.
    hint: Cell<Option<SocketAddrV6>>,
    /// The last address handed to the stack.
    resolved: Cell<Option<SocketAddrV6>>,
}

enum Next {
    Pair(PairRequest),
    Stop,
}

pub(crate) fn run(shared: Arc<Shared>, inbox: async_channel::Receiver<Request>) {
    // One stack per thread start; a restart after a panic leaks the old one.
    let matter: &'static Matter<'static> = Box::leak(Box::<Matter<'static>>::new_uninit())
        .init_with(Matter::init(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 0));
    futures_lite::future::block_on(main(matter, &shared, &inbox));
    inbox.close();
}

async fn main(matter: &'static Matter<'static>, shared: &Shared, inbox: &async_channel::Receiver<Request>) {
    let bind: SocketAddr = "[::]:0".parse().unwrap();
    let socket = match async_io::Async::<UdpSocket>::bind(bind) {
        Ok(socket) => socket,
        Err(error) => {
            // No IPv6 in this kernel, most likely.
            shared.update(|status| status.last_error = Some(format!("socket: {error}")));
            shared.pairing.store(false, Ordering::SeqCst);
            return;
        }
    };
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);

    let mdns = ServiceDaemon::new().ok();
    let operational = mdns.as_ref().and_then(|mdns| mdns.browse("_matter._tcp.local.").ok());
    let ctx = Ctx {
        matter,
        crypto: &crypto,
        shared,
        mdns,
        operational,
        seen: RefCell::new(HashMap::new()),
        hint: Cell::new(None),
        resolved: Cell::new(None),
    };

    let mut active = store::load(&shared.config.state_path).and_then(|stored| match restore(&ctx, &stored) {
        Ok(fab_idx) => Some(Active { fab_idx, stored }),
        Err(error) => {
            shared.update(|status| {
                status.link = Link::Down;
                status.last_error = Some(format!("pairing not restored: {error:?}"));
            });
            None
        }
    });
    ctx.hint.set(active.as_ref().and_then(|active| active.stored.address));

    #[cfg(feature = "ble")]
    let mut btp = None;
    let mut pending: Option<PairRequest> = None;

    loop {
        if let Some(request) = pending.take() {
            let paired = pair(
                &ctx,
                &socket,
                &request,
                #[cfg(feature = "ble")]
                &mut btp,
            )
            .await;
            drop(request);
            match paired {
                Ok(paired) => {
                    ctx.hint.set(paired.stored.address);
                    let device = device_of(&paired.stored);
                    active = Some(paired);
                    shared.update(|status| {
                        status.link = Link::Up;
                        status.device = Some(device);
                        status.level = None;
                        status.last_error = None;
                        status.pairing = Some(Pairing { stage: "done", error: None, detail: None });
                    });
                    shared.pairing.store(false, Ordering::SeqCst);
                    (shared.config.notify)(Event::Paired);
                }
                Err(failure) => {
                    ctx.hint.set(None);
                    shared.update(|status| {
                        status.pairing = Some(Pairing {
                            stage: "failed",
                            error: Some(failure.code),
                            detail: (!failure.detail.is_empty()).then_some(failure.detail),
                        });
                    });
                    shared.pairing.store(false, Ordering::SeqCst);
                    (shared.config.notify)(Event::PairingFailed(failure.code));
                }
            }
            continue;
        }

        let transport = pin!(matter.run(&crypto, &socket, &socket, NoNetwork));
        let resolver = pin!(resolver(&ctx));
        let work = pin!(operate(&ctx, &mut active, inbox));
        match select3(transport, resolver, work).await {
            Either3::First(result) => {
                shared.update(|status| status.last_error = Some(format!("transport stopped: {result:?}")));
                Timer::after(Duration::from_secs(2)).await;
            }
            Either3::Second(never) => never,
            Either3::Third(Next::Pair(request)) => pending = Some(request),
            Either3::Third(Next::Stop) => return,
        }
    }
}

/// Puts the fabric of the file back into the stack.
fn restore<C: Crypto>(ctx: &Ctx<'_, C>, stored: &Stored) -> Result<NonZeroU8, Error> {
    let mut key = CanonPkcSecretKey::new();
    key.try_load_from_slice(&stored.key)?;
    let mut ipk = CanonAeadKey::new();
    ipk.try_load_from_slice(&stored.ipk)?;
    ctx.matter.with_state(|state| {
        state
            .fabrics
            .add(
                ctx.crypto,
                key.reference(),
                &stored.rcac,
                &stored.noc,
                &[],
                Some(ipk.reference()),
                ADMIN_VENDOR_ID,
                CONTROLLER_NODE_ID,
            )
            .map(|fabric| fabric.fab_idx())
    })
}

/// The stack forgets the fabric and its sessions.
fn forget<C>(ctx: &Ctx<'_, C>, fab_idx: NonZeroU8, node_id: u64) {
    ctx.matter.with_state(|state| {
        state.sessions.remove_case_for_peer(fab_idx, node_id);
        let _ = state.fabrics.remove(fab_idx);
    });
}

/// Requests and checks, until a pairing is asked for.
async fn operate<C: Crypto>(
    ctx: &Ctx<'_, C>,
    active: &mut Option<Active>,
    inbox: &async_channel::Receiver<Request>,
) -> Next {
    let mut failures = 0usize;
    let mut check_at = Instant::now();

    loop {
        let wait = match active {
            Some(_) => check_at.saturating_duration_since(Instant::now()),
            None => StdDuration::from_secs(86_400),
        };
        let command = {
            let request = pin!(inbox.recv());
            let timer = pin!(Timer::after(Duration::from_millis(wait.as_millis() as u64)));
            match select(request, timer).await {
                Either::First(Err(_)) => return Next::Stop,
                Either::First(Ok(Request::Pair(request))) => {
                    if active.is_some() {
                        ctx.shared.pairing.store(false, Ordering::SeqCst);
                        ctx.shared.update(|status| {
                            status.pairing =
                                Some(Pairing { stage: "failed", error: Some("dimmer_already_paired"), detail: None })
                        });
                        continue;
                    }
                    return Next::Pair(request);
                }
                Either::First(Ok(Request::Unpair)) => {
                    if let Some(active) = active.take() {
                        unpair(ctx, active).await;
                    }
                    continue;
                }
                Either::First(Ok(Request::Share { passcode, discriminator })) => {
                    if let Some(active) = active.as_ref() {
                        let opened = answered(open_window(ctx, active, passcode, discriminator)).await;
                        ctx.shared.update(|status| {
                            let Some(share) = &mut status.share else { return };
                            match opened {
                                Ok(()) => share.stage = "open",
                                Err(error) => {
                                    share.stage = "failed";
                                    share.detail = Some(format!("{error:?}"));
                                }
                            }
                        });
                    }
                    continue;
                }
                Either::First(Ok(Request::Command)) => match ctx.shared.slot.lock().unwrap().take() {
                    Some(command) => Some(command),
                    // Only an `OnLevel` to write: the check below does it.
                    None if ctx.shared.on_level.lock().unwrap().owed().is_some() => None,
                    None => continue,
                },
                Either::Second(()) => None,
            }
        };
        let Some(active) = active.as_ref() else { continue };

        let delivered = answered(deliver(ctx, active, command)).await;
        let was = ctx.shared.status.lock().unwrap().link;
        match delivered {
            Ok(seen) => {
                failures = 0;
                check_at = Instant::now() + CHECK_EVERY;
                ctx.shared.update(|status| {
                    status.link = Link::Up;
                    status.last_error = None;
                    // A reading overtaken by a command says nothing.
                    status.found = match command {
                        None if ctx.shared.slot.lock().unwrap().is_none() => seen,
                        _ => None,
                    };
                    match command {
                        Some(LevelCommand::Move { level, .. }) => status.level = Some(level),
                        Some(LevelCommand::Off) => status.level = Some(0),
                        Some(LevelCommand::On) => status.level = None,
                        // What the dimmer says it is at, its own switch included.
                        None => status.level = seen.or(status.level),
                    }
                });
                if was == Link::Down {
                    (ctx.shared.config.notify)(Event::LinkBack);
                }
                let owed = ctx.shared.on_level.lock().unwrap().owed();
                if let Some(level) = owed {
                    // Retried with the next check if the dimmer does not take it.
                    if answered(write_on_level(ctx, active, level)).await.is_ok() {
                        ctx.shared.on_level.lock().unwrap().written = Some(level);
                    }
                }
            }
            Err(error) => {
                // The session may be stale (the dimmer restarted): the next
                // attempt resolves the address and runs CASE again.
                ctx.matter.with_state(|state| {
                    state.sessions.remove_case_for_peer(active.fab_idx, active.stored.node_id);
                });
                check_at = Instant::now() + RETRY_AFTER[failures.min(RETRY_AFTER.len() - 1)];
                failures += 1;
                let reason = format!("{error:?}");
                ctx.shared.update(|status| {
                    status.link = Link::Down;
                    status.found = None;
                    status.last_error = Some(reason.clone());
                });
                if was != Link::Down {
                    (ctx.shared.config.notify)(Event::LinkLost(reason));
                }
            }
        }
    }
}

/// One command, or the check that the dimmer still answers, which reads
/// where it is: 0 when off.
async fn deliver<C: Crypto>(
    ctx: &Ctx<'_, C>,
    active: &Active,
    command: Option<LevelCommand>,
) -> Result<Option<u8>, Error> {
    let endpoint = active.stored.endpoint;
    let exchange = Exchange::initiate(ctx.matter, ctx.crypto, active.fab_idx, active.stored.node_id).await?;
    match command {
        Some(LevelCommand::Move { level, transition_ds }) => {
            exchange
                .level_control()
                .move_to_level_with_on_off(endpoint, |request| {
                    request
                        .level(level.clamp(1, 254))?
                        .transition_time(Nullable::some(transition_ds))?
                        .options_mask(Default::default())?
                        .options_override(Default::default())?
                        .end()
                })
                .await
                .map(|()| None)
        }
        Some(LevelCommand::Off) => exchange.on_off().off(endpoint).await.map(|()| None),
        Some(LevelCommand::On) => exchange.on_off().on(endpoint).await.map(|()| None),
        None => {
            let level = exchange.level_control().current_level_read(endpoint).await?;
            let on = Exchange::initiate(ctx.matter, ctx.crypto, active.fab_idx, active.stored.node_id)
                .await?
                .on_off()
                .on_off_read(endpoint)
                .await?;
            Ok(Some(if on { level.into_option().unwrap_or(0) } else { 0 }))
        }
    }
}

/// Has the dimmer take a second controller that knows `passcode`
/// (`OpenCommissioningWindow`), in place of any window it had open.
async fn open_window<C: Crypto>(
    ctx: &Ctx<'_, C>,
    active: &Active,
    passcode: u32,
    discriminator: u16,
) -> Result<(), Error> {
    /// The least Matter allows: the passcode is random and short-lived.
    const ITERATIONS: u32 = 1_000;
    /// The command must follow its announcement within this long.
    const TIMED_MS: u16 = 5_000;

    let salt: [u8; 32] = rand::random();
    let password: Spake2pVerifierPassword = passcode.to_le_bytes().into();
    let mut verifier = Spake2pVerifierStr::new();
    Spake2P::compute_verifier(ctx.crypto, password.reference(), ITERATIONS, &salt, &mut verifier)?;

    let initiate = || Exchange::initiate(ctx.matter, ctx.crypto, active.fab_idx, active.stored.node_id);
    let command = |command: u32| (ROOT_ENDPOINT_ID, adm_comm::FULL_CLUSTER.id, command);

    // Refused when no window is open: of no consequence.
    let (endpoint, cluster, revoke) = command(adm_comm::CommandId::RevokeCommissioning as u32);
    let _ = invoke_cmd(initiate().await?, Some(TIMED_MS), |message| {
        message
            .timed_request(true)?
            .invoke_requests()?
            .push()?
            .path(endpoint, cluster, revoke)?
            .data(|writer| {
                writer.start_struct(&TLVTag::Context(1))?;
                Ok(writer.end_container()?)
            })?
            .end()?
            .end()?
            .end()
    })
    .await;

    let (endpoint, cluster, open) = command(adm_comm::CommandId::OpenCommissioningWindow as u32);
    invoke_cmd(initiate().await?, Some(TIMED_MS), |message| {
        message
            .timed_request(true)?
            .invoke_requests()?
            .push()?
            .path(endpoint, cluster, open)?
            .data_builder::<OpenCommissioningWindowRequestBuilder<_>>()?
            .commissioning_timeout(SHARE_SECS)?
            .pake_passcode_verifier(OctetStr::new(verifier.access()))?
            .discriminator(discriminator)?
            .iterations(ITERATIONS)?
            .salt(OctetStr::new(&salt))?
            .end()?
            .end()?
            .end()?
            .end()
    })
    .await
}

async fn write_on_level<C: Crypto>(ctx: &Ctx<'_, C>, active: &Active, level: u8) -> Result<(), Error> {
    Exchange::initiate(ctx.matter, ctx.crypto, active.fab_idx, active.stored.node_id)
        .await?
        .level_control()
        .on_level_write(active.stored.endpoint, Nullable::some(level))
        .await
}

/// Tells the dimmer to drop our fabric if it answers, then forgets it here.
async fn unpair<C: Crypto>(ctx: &Ctx<'_, C>, active: Active) {
    let told = answered(async {
        let exchange = Exchange::initiate(ctx.matter, ctx.crypto, active.fab_idx, active.stored.node_id).await?;
        let handle = exchange
            .operational_credentials()
            .remove_fabric(ROOT_ENDPOINT_ID, |request| request.fabric_index(active.stored.device_fabric_index)?.end())
            .await?;
        // The dimmer drops the session with the fabric: no acknowledgement
        // is owed past its answer.
        let _ = handle.complete().await;
        Ok(())
    })
    .await;
    let _ = told;

    forget(ctx, active.fab_idx, active.stored.node_id);
    store::remove(&ctx.shared.config.state_path);
    ctx.hint.set(None);
    ctx.shared.update(|status| {
        status.link = Link::Unpaired;
        status.device = None;
        status.level = None;
        status.share = None;
        status.last_error = None;
    });
    (ctx.shared.config.notify)(Event::Removed);
}

async fn timed<T>(secs: u64, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let work = pin!(work);
    let timeout = pin!(Timer::after(Duration::from_secs(secs)));
    match select(work, timeout).await {
        Either::First(result) => result,
        Either::Second(()) => Err(ErrorCode::RxTimeout.into()),
    }
}

async fn answered<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    timed(ANSWER_SECS, work).await
}

/// Resolves once the pairing is cancelled.
pub(crate) async fn cancelled(shared: &Shared) {
    while !shared.cancel.load(Ordering::SeqCst) {
        Timer::after(Duration::from_millis(200)).await;
    }
}

/// `work`, unless it takes more than `secs` or the pairing is cancelled.
pub(crate) async fn guarded<T>(
    shared: &Shared,
    secs: u64,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    let work = pin!(work);
    let timeout = pin!(Timer::after(Duration::from_secs(secs)));
    let cancel = pin!(cancelled(shared));
    match select3(work, timeout, cancel).await {
        Either3::First(result) => result,
        Either3::Second(()) => Err(Failure::new("dimmer_pairing_timeout")),
        Either3::Third(()) => Err(Failure::new("dimmer_pairing_cancelled")),
    }
}

fn is(error: &Error, code: ErrorCode) -> bool {
    error.code() == code
}

/// The best address of a resolved service: link-local IPv6 needs no router
/// and is what Matter expects; IPv4 goes through the dual-stack socket.
fn best_address(resolved: &ResolvedService) -> Option<SocketAddrV6> {
    resolved
        .addresses
        .iter()
        .map(|address| match address {
            ScopedIp::V6(v6) => {
                let rank = if v6.addr().is_unicast_link_local() { 2 } else { 1 };
                (rank, SocketAddrV6::new(*v6.addr(), resolved.port, 0, v6.scope_id().index))
            }
            ScopedIp::V4(v4) => (0, SocketAddrV6::new(v4.addr().to_ipv6_mapped(), resolved.port, 0, 0)),
            _ => (-1, SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
        })
        .filter(|(rank, _)| *rank >= 0)
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, address)| address)
}

/// First label of a DNS name, the way two spellings of it compare.
fn first_label(name: &str) -> String {
    name.split('.').next().unwrap_or(name).to_ascii_lowercase()
}

/// Answers the stack's operational lookups from what `mdns-sd` browses: the
/// stack's own responder, which wants port 5353 for itself, is never started.
pub(crate) async fn resolver<C>(ctx: &Ctx<'_, C>) -> ! {
    let responder = ctx.matter.transport().mdns_responder();
    let mut wanted: Option<(String, Instant)> = None;
    let mut browsing = ctx.operational.is_some();

    loop {
        let mut ended = false;
        {
            let request = pin!(responder.wait_resolve_request());
            let event = pin!(async {
                match &ctx.operational {
                    Some(events) if browsing => events.recv_async().await.ok(),
                    _ => core::future::pending().await,
                }
            });
            let tick = pin!(Timer::after(Duration::from_millis(500)));
            match select3(request, event, tick).await {
                Either3::First(service) => {
                    let mut name = MatterString::<128>::new();
                    service.instance_name(&mut name);
                    if wanted.as_ref().is_none_or(|(wanted, _)| wanted != name.as_str()) {
                        wanted = Some((name.as_str().to_string(), Instant::now()));
                    }
                }
                Either3::Second(Some(ServiceEvent::ServiceResolved(resolved))) => {
                    if let Some(address) = best_address(&resolved) {
                        ctx.seen.borrow_mut().insert(first_label(&resolved.fullname), address);
                    }
                }
                Either3::Second(Some(ServiceEvent::ServiceRemoved(_, fullname))) => {
                    ctx.seen.borrow_mut().remove(&first_label(&fullname));
                }
                Either3::Second(Some(_)) => {}
                Either3::Second(None) => ended = true,
                Either3::Third(()) => {}
            }
        }
        if ended {
            browsing = false;
        }

        if let Some((name, since)) = &wanted {
            let found = ctx
                .seen
                .borrow()
                .get(&first_label(name))
                .copied()
                .or_else(|| ctx.hint.get().filter(|_| since.elapsed() >= HINT_AFTER));
            if let Some(address) = found {
                ctx.matter.transport().try_deposit_mdns_resolve(
                    &MdnsRemoteService {
                        instance_name: DottedName(name),
                        port: Some(address.port()),
                        addrs: core::iter::once(IpAddr::V6(*address.ip())),
                        txt: core::iter::empty::<(&str, &str)>(),
                        scope_id: address.scope_id(),
                    },
                    &[],
                );
                ctx.resolved.set(Some(address));
                wanted = None;
            }
        }
    }
}

/// A dimmer in pairing mode on the network, by the discriminator of its code.
async fn find_commissionable<C>(
    ctx: &Ctx<'_, C>,
    filter: &CommissionableFilter,
    secs: u64,
) -> Result<SocketAddrV6, Failure> {
    const SERVICE: &str = "_matterc._udp.local.";
    let Some(mdns) = &ctx.mdns else {
        return Err(Failure::new("dimmer_not_found"));
    };
    let events = mdns.browse(SERVICE).map_err(|error| Failure::of("dimmer_not_found", error))?;

    let deadline = Instant::now() + StdDuration::from_secs(secs);
    let mut found: HashMap<String, SocketAddrV6> = HashMap::new();
    // Once one is found, others get a moment to show up: two dimmers with the
    // same short discriminator must not be confused.
    let mut settle: Option<Instant> = None;

    let result = loop {
        let until = settle.unwrap_or(deadline).min(deadline);
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break match found.len() {
                0 => Err(Failure::new("dimmer_not_found")),
                1 => Ok(*found.values().next().unwrap()),
                _ => Err(Failure::new("dimmer_ambiguous")),
            };
        }
        if ctx.shared.cancel.load(Ordering::SeqCst) {
            break Err(Failure::new("dimmer_pairing_cancelled"));
        }
        let event = pin!(events.recv_async());
        let timer = pin!(Timer::after(Duration::from_millis(left.as_millis().min(200) as u64)));
        let Either::First(event) = select(event, timer).await else { continue };
        let Ok(ServiceEvent::ServiceResolved(resolved)) = event else {
            if event.is_err() {
                break Err(Failure::new("dimmer_not_found"));
            }
            continue;
        };
        let Some(discriminator) =
            resolved.txt_properties.get_property_val_str("D").and_then(|text| text.parse::<u16>().ok())
        else {
            continue;
        };
        let matches = filter.discriminator.is_some_and(|long| long == discriminator)
            || filter.short_discriminator.is_some_and(|short| u16::from(short) == discriminator >> 8);
        let open = resolved.txt_properties.get_property_val_str("CM") != Some("0");
        if let (true, true, Some(address)) = (matches, open, best_address(&resolved)) {
            found.insert(resolved.fullname.clone(), address);
            settle.get_or_insert(Instant::now() + StdDuration::from_secs(1));
        }
    };
    let _ = mdns.stop_browse(SERVICE);
    result
}

/// Commissions the dimmer the request describes.
async fn pair<C: Crypto>(
    ctx: &Ctx<'_, C>,
    socket: &async_io::Async<UdpSocket>,
    request: &PairRequest,
    #[cfg(feature = "ble")] btp: &mut Option<&'static rs_matter::transport::network::btp::Btp>,
) -> Result<Active, Failure> {
    let (passcode, filter) =
        parse_setup_code(&request.code).map_err(|error| Failure::of("invalid_setup_code", error))?;

    let address = match (request.address, request.transport) {
        (Some(address), _) => Some(address),
        (None, Transport::Ble) => None,
        (None, transport) => {
            ctx.shared.stage("scanning");
            let secs = match transport {
                Transport::Auto if cfg!(feature = "ble") => FIND_IP_FIRST_SECS,
                _ => FIND_IP_SECS,
            };
            match find_commissionable(ctx, &filter, secs).await {
                Ok(address) => Some(address),
                Err(failure) if failure.code == "dimmer_not_found" && transport == Transport::Auto => None,
                Err(failure) => return Err(failure),
            }
        }
    };

    let Some(address) = address else {
        #[cfg(feature = "ble")]
        {
            let window = ctx.shared.config.ble_window.as_ref();
            if !window.is_none_or(|window| window(true)) {
                return Err(Failure::new("ble_unavailable"));
            }
            let paired = crate::ble::pair(ctx, socket, request, passcode, &filter, btp).await;
            if let Some(window) = window {
                window(false);
            }
            return paired;
        }
        #[cfg(not(feature = "ble"))]
        return Err(Failure::new(if request.transport == Transport::Ble { "ble_unavailable" } else { "dimmer_not_found" }));
    };

    // Where the dimmer answers PASE is where CASE is tried if mDNS does not
    // show it afterwards.
    ctx.hint.set(Some(address));
    let transport = pin!(ctx.matter.run(ctx.crypto, socket, socket, NoNetwork));
    let resolver = pin!(resolver(ctx));
    let work = pin!(commission(ctx, Address::Udp(SocketAddr::V6(address)), passcode, None, request.endpoint));
    match select3(transport, resolver, work).await {
        Either3::First(result) => Err(Failure::of("dimmer_pairing_failed", result)),
        Either3::Second(never) => never,
        Either3::Third(result) => result.map(|mut active| {
            // What mDNS gave if it answered, else where the pairing was done.
            active.stored.address = active.stored.address.or(Some(address));
            let _ = store::save(&ctx.shared.config.state_path, &active.stored);
            active
        }),
    }
}

/// The stages of rs-matter's commissioner, as the pairing shows them.
struct Hooks<'a> {
    shared: &'a Shared,
    /// PASE is established: a failure from here on is not a wrong code.
    past_pase: AtomicBool,
}

impl CommissionHooks for Hooks<'_> {
    fn step(&self, step: CommissionStep) {
        match step {
            CommissionStep::Pase => self.shared.stage("pase"),
            CommissionStep::FindOperational | CommissionStep::CommissioningComplete => self.shared.stage("case"),
            CommissionStep::Cleanup => {}
            _ => {
                self.past_pase.store(true, Ordering::SeqCst);
                self.shared.stage("commissioning");
            }
        }
    }

    async fn cancelled(&self) {
        cancelled(self.shared).await
    }
}

/// A new fabric, PASE, the commissioning steps up to `AddNOC`, the Wi-Fi
/// network when the dimmer has none yet, then CASE and
/// `CommissioningComplete`. On failure nothing is left in the stack.
pub(crate) async fn commission<C: Crypto>(
    ctx: &Ctx<'_, C>,
    address: Address,
    passcode: u32,
    wifi: Option<&Wifi>,
    endpoint: u16,
) -> Result<Active, Failure> {
    let failed = |error: Error| Failure::of("dimmer_pairing_failed", error);
    let crypto = ctx.crypto;
    let matter = ctx.matter;

    // A root CA for this dimmer only; it signs the two NOCs directly and its
    // key is not kept: another pairing makes another fabric.
    let mut rcac_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut rcac_gen = RcacGenerator::new(&mut rcac_buf);
    let (rcac_priv, rcac) = rcac_gen.generate(crypto, FABRIC_ID, VALID_FOREVER).map_err(failed)?;

    let controller_key = crypto.generate_secret_key().map_err(failed)?;
    let mut csr_buf = [0u8; 256];
    let controller_csr = controller_key.csr(&mut csr_buf).map_err(failed)?;
    let mut controller_key_canon = CanonPkcSecretKey::new();
    controller_key.write_canon(&mut controller_key_canon).map_err(failed)?;

    let mut noc_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut noc_generator = NocGenerator::create(rcac_priv.reference(), rcac, &[], &mut noc_buf).map_err(failed)?;
    let controller_noc =
        noc_generator.generate(crypto, controller_csr, CONTROLLER_NODE_ID, &[], VALID_FOREVER).map_err(failed)?;

    let mut ipk = CanonAeadKey::new();
    crypto.rand().map_err(failed)?.fill_bytes(ipk.access_mut());

    let mut stored = Stored {
        rcac: rcac.to_vec(),
        noc: controller_noc.to_vec(),
        key: controller_key_canon.access().to_vec(),
        ipk: ipk.access().to_vec(),
        node_id: DEVICE_NODE_ID,
        endpoint,
        device_fabric_index: 0,
        min_level: None,
        max_level: None,
        vendor_id: None,
        product_id: None,
        address: None,
    };

    let fab_idx = matter
        .with_state(|state| {
            state
                .fabrics
                .add(
                    crypto,
                    controller_key_canon.reference(),
                    rcac,
                    controller_noc,
                    &[],
                    Some(ipk.reference()),
                    ADMIN_VENDOR_ID,
                    CONTROLLER_NODE_ID,
                )
                .map(|fabric| fabric.fab_idx())
        })
        .map_err(failed)?;

    let mut commissioner_buf = [0u8; MAX_CERT_TLV_LEN];
    let mut commissioner = Commissioner::new(matter, crypto, fab_idx, &mut noc_generator, &mut commissioner_buf);
    let options = CommissionOptions {
        fail_safe_secs: FAIL_SAFE_SECS,
        // rs-matter has no attestation verification yet: the dimmer is
        // trusted on its setup code, which the user read on its label.
        allow_test_attestation: true,
    };
    let hooks = Hooks { shared: ctx.shared, past_pase: AtomicBool::new(false) };

    let outcome: Result<(), Failure> = async {
        ctx.resolved.set(None);
        let phase1 = timed(
            PASE_SECS,
            commissioner.commission(address, passcode, &options, DEVICE_NODE_ID, VALID_FOREVER, &hooks),
        )
        .await
        .map_err(|error| {
            let code = if is(&error, ErrorCode::Cancelled) {
                "dimmer_pairing_cancelled"
            } else if is(&error, ErrorCode::RxTimeout) {
                "dimmer_pairing_timeout"
            } else if hooks.past_pase.load(Ordering::SeqCst) {
                "dimmer_pairing_failed"
            } else {
                "pase_failed"
            };
            Failure::of(code, error)
        })?;
        stored.device_fabric_index = phase1.fabric_index.get();

        if let Some(wifi) = wifi {
            let joined = guarded(ctx.shared, WIFI_SECS, join_wifi(ctx, phase1.pase_session_id, wifi)).await;
            if let Err(failure) = joined {
                let _ = answered(commissioner.disarm_fail_safe(phase1.pase_session_id)).await;
                commissioner.end_pase(phase1.pase_session_id);
                return Err(failure);
            }
        }

        timed(CASE_SECS, commissioner.complete_via_case(&phase1, &hooks)).await.map_err(|error| {
            let code = if is(&error, ErrorCode::Cancelled) {
                "dimmer_pairing_cancelled"
            } else if is(&error, ErrorCode::RxTimeout) {
                // Commissioned, but never seen on the network.
                if wifi.is_some() { "wifi_join_failed" } else { "dimmer_pairing_timeout" }
            } else {
                "dimmer_pairing_failed"
            };
            Failure::of(code, error)
        })?;
        Ok(())
    }
    .await;

    if let Err(failure) = outcome {
        forget(ctx, fab_idx, DEVICE_NODE_ID);
        return Err(failure);
    }

    stored.address = ctx.resolved.get();
    describe(ctx, fab_idx, &mut stored).await;
    Ok(Active { fab_idx, stored })
}

/// What the dimmer says of itself; none of it is needed to drive it.
async fn describe<C: Crypto>(ctx: &Ctx<'_, C>, fab_idx: NonZeroU8, stored: &mut Stored) {
    let (matter, crypto, node, endpoint) = (ctx.matter, ctx.crypto, stored.node_id, stored.endpoint);
    stored.min_level = answered(async {
        Exchange::initiate(matter, crypto, fab_idx, node).await?.level_control().min_level_read(endpoint).await
    })
    .await
    .ok();
    stored.max_level = answered(async {
        Exchange::initiate(matter, crypto, fab_idx, node).await?.level_control().max_level_read(endpoint).await
    })
    .await
    .ok();
    stored.vendor_id = answered(async {
        Exchange::initiate(matter, crypto, fab_idx, node)
            .await?
            .basic_information()
            .vendor_id_read(ROOT_ENDPOINT_ID)
            .await
    })
    .await
    .ok();
    stored.product_id = answered(async {
        Exchange::initiate(matter, crypto, fab_idx, node)
            .await?
            .basic_information()
            .product_id_read(ROOT_ENDPOINT_ID)
            .await
    })
    .await
    .ok();
}

/// `AddOrUpdateWiFiNetwork` then `ConnectNetwork`, over the PASE session the
/// first phase left open. The passphrase goes nowhere else.
async fn join_wifi<C: Crypto>(ctx: &Ctx<'_, C>, pase_session_id: u32, wifi: &Wifi) -> Result<(), Failure> {
    let failed = |error: Error| Failure::of("wifi_join_failed", error);
    let refused = |status: NetworkCommissioningStatusEnum| {
        let code = match status {
            NetworkCommissioningStatusEnum::NetworkNotFound => "wifi_network_not_visible",
            NetworkCommissioningStatusEnum::AuthFailure => "wifi_auth_failed",
            _ => "wifi_join_failed",
        };
        Failure::of(code, status)
    };
    let ssid = wifi.ssid.as_bytes();
    let passphrase = wifi.passphrase.as_bytes();
    let (matter, crypto) = (ctx.matter, ctx.crypto);

    ctx.shared.stage("wifi_sending");
    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, pase_session_id).map_err(failed)?;
    let handle = exchange
        .network_commissioning()
        .add_or_update_wi_fi_network(ROOT_ENDPOINT_ID, |request| {
            request.ssid(OctetStr::new(ssid))?.credentials(OctetStr::new(passphrase))?.breadcrumb(None)?.end()
        })
        .await
        .map_err(failed)?;
    let status = handle.response().and_then(|response| Ok(response.networking_status()?)).map_err(failed)?;
    handle.complete().await.map_err(failed)?;
    if status != NetworkCommissioningStatusEnum::Success {
        return Err(refused(status));
    }

    // A dimmer with a single radio answers this one once it has joined, then
    // leaves Bluetooth.
    ctx.shared.stage("wifi_joining");
    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, pase_session_id).map_err(failed)?;
    let handle = exchange
        .network_commissioning()
        .connect_network(ROOT_ENDPOINT_ID, |request| request.network_id(OctetStr::new(ssid))?.breadcrumb(None)?.end())
        .await
        .map_err(failed)?;
    let status = handle.response().and_then(|response| Ok(response.networking_status()?)).map_err(failed)?;
    let _ = handle.complete().await;
    if status != NetworkCommissioningStatusEnum::Success {
        return Err(refused(status));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The example device of the Matter specification.
    #[test]
    fn reads_the_qr_payload() {
        let (passcode, filter) = parse_setup_code(" MT:Y.K9042C00KA0648G00\n").unwrap();
        assert_eq!(passcode, 20_202_021);
        assert_eq!(filter.discriminator, Some(3840));
    }

    #[test]
    fn reads_the_manual_code_however_it_is_spaced() {
        for code in ["34970112332", "3497-011-2332", "3497 011 2332"] {
            let (passcode, filter) = parse_setup_code(code).unwrap();
            assert_eq!(passcode, 20_202_021, "{code}");
            assert_eq!(filter.short_discriminator, Some(15), "{code}");
            assert_eq!(filter.discriminator, None, "{code}");
        }
    }

    #[test]
    fn refuses_what_is_not_a_setup_code() {
        for code in ["", "34970112331", "3497011233", "1234", "MT:", "MT:nonsense", "hello world"] {
            assert!(parse_setup_code(code).is_err(), "{code:?}");
        }
    }

    #[test]
    fn two_spellings_of_an_instance_name_compare() {
        assert_eq!(
            first_label("ABCDEF0123456789-000000000001B66A._matter._tcp.local."),
            first_label("abcdef0123456789-000000000001b66a._matter._tcp.local")
        );
    }
}
