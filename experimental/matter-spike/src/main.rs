//! Throwaway Matter controller spike (ACC-005, step 0).
//!
//! Commissions a Matter dimmer and drives its Level Control cluster: the
//! smallest program that answers "can the Pi be the only Matter controller, in
//! pure Rust?".
//!
//! ```text
//! matter-spike ip  [PASSCODE] [PEER_ADDR] [ENDPOINT]
//! matter-spike ble CODE SSID PASSPHRASE [ENDPOINT]
//! ```
//!
//! `ip` reaches a device that is already on the network. Its defaults match the
//! rs-matter test device (`dimmable_light` example): passcode `20202021`, peer
//! `[::1]:5540`, endpoint `1`.
//!
//! `ble` takes a factory-fresh device: `CODE` is the QR payload (`MT:...`) or
//! the 11/21-digit manual code from its label. The device is found over BLE,
//! given the Wi-Fi network, then found again over mDNS for CASE. It needs BlueZ
//! with LE enabled and access to the system D-Bus.

use core::future::Future;
use core::num::NonZeroU8;
use core::pin::pin;

use std::net::{SocketAddr, SocketAddrV6, UdpSocket};
use std::process::ExitCode;

use log::{error, info, warn};

use rs_matter::cert::gen::VALID_FOREVER;
use rs_matter::cert::{MAX_CERT_TLV_AND_ASN1_LEN, MAX_CERT_TLV_LEN};
use rs_matter::crypto::{
    default_crypto, CanonAeadKey, CanonPkcSecretKey, Crypto, Rng as _, SecretKey, SigningSecretKey,
};
use rs_matter::dm::clusters::app::level_control::LevelControlClient as _;
use rs_matter::dm::clusters::net_comm::{
    NetworkCommissioningClient as _, NetworkCommissioningStatusEnum,
};
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_COMM, TEST_DEV_DET};
use rs_matter::dm::ROOT_ENDPOINT_ID;
use rs_matter::error::{Error, ErrorCode};
use rs_matter::onboard::cac::RcacGenerator;
use rs_matter::onboard::noc::NocGenerator;
use rs_matter::onboard::{CommissionOptions, Commissioner};
use rs_matter::pairing::qr::QrPayload;
use rs_matter::sc::ExchangeInitiator as _;
use rs_matter::tlv::{Nullable, OctetStr};
use rs_matter::transport::exchange::Exchange;
use rs_matter::transport::network::btp::bluez::{run_central, scan};
use rs_matter::transport::network::btp::Btp;
use rs_matter::transport::network::mdns::{CommissionableFilter, DottedName, MdnsRemoteService};
use rs_matter::transport::network::{
    Address, ChainedNetwork, IpAddr, MatterRemoteService, NoNetwork,
};
use rs_matter::utils::futures::{select, select3, Either, Either3};
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::utils::storage::String as MatterString;
use rs_matter::utils::timers::{Duration, Timer};
use rs_matter::utils::zbus::Connection;
use rs_matter::Matter;

use static_cell::StaticCell;

const FABRIC_ID: u64 = 1;
const CONTROLLER_NODE_ID: u64 = 112233;
const DEVICE_NODE_ID: u64 = 112234;
const ADMIN_VENDOR_ID: u16 = 0xFFF1;

const STEP_TIMEOUT_SECS: u64 = 90;
const SCAN_TIMEOUT_SECS: u16 = 60;

static MATTER: StaticCell<Matter> = StaticCell::new();
static BTP: StaticCell<Btp> = StaticCell::new();

enum Mode {
    Ip {
        passcode: u32,
        peer: SocketAddrV6,
    },
    Ble {
        code: String,
        ssid: String,
        passphrase: String,
    },
}

struct Args {
    mode: Mode,
    endpoint: u16,
}

/// The Wi-Fi network handed to the device between the two commissioning phases.
struct Wifi<'a> {
    ssid: &'a str,
    passphrase: &'a str,
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("matter-spike: {message}");
            eprintln!("usage: matter-spike ip [PASSCODE] [PEER_ADDR] [ENDPOINT]");
            eprintln!("       matter-spike ble CODE SSID PASSPHRASE [ENDPOINT]");
            return ExitCode::FAILURE;
        }
    };

    match futures_lite::future::block_on(run(args)) {
        Ok(()) => {
            println!("matter-spike: ok");
            ExitCode::SUCCESS
        }
        Err(e) => {
            error!("matter-spike: FAILED: {e:?}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let endpoint = |text: Option<String>| match text {
        Some(text) => text.parse().map_err(|e| format!("endpoint: {e}")),
        None => Ok(1),
    };

    match args.next().as_deref() {
        Some("ip") => {
            let passcode = match args.next() {
                Some(text) => text.parse().map_err(|e| format!("passcode: {e}"))?,
                None => 20202021,
            };
            let peer = args.next().unwrap_or_else(|| "[::1]:5540".into());
            let SocketAddr::V6(peer) = peer.parse().map_err(|e| format!("peer address: {e}"))?
            else {
                return Err("peer address must be IPv6, e.g. [fe80::1%wlan0]:5540".into());
            };
            Ok(Args {
                mode: Mode::Ip { passcode, peer },
                endpoint: endpoint(args.next())?,
            })
        }
        Some("ble") => {
            let mut required = |name: &str| args.next().ok_or(format!("missing {name}"));
            let code = required("CODE")?;
            let ssid = required("SSID")?;
            let passphrase = required("PASSPHRASE")?;
            Ok(Args {
                mode: Mode::Ble {
                    code,
                    ssid,
                    passphrase,
                },
                endpoint: endpoint(args.next())?,
            })
        }
        other => Err(format!("unknown transport {other:?}")),
    }
}

async fn run(args: Args) -> Result<(), Error> {
    let bind: SocketAddr = "[::]:0".parse().unwrap();
    let socket =
        async_io::Async::<UdpSocket>::bind(bind).map_err(|_| ErrorCode::NoNetworkInterface)?;

    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    let matter =
        MATTER
            .uninit()
            .init_with(Matter::init(&TEST_DEV_DET, TEST_DEV_COMM, &TEST_DEV_ATT, 0));

    match &args.mode {
        Mode::Ip { passcode, peer } => {
            let address = Address::Udp(SocketAddr::V6(*peer));
            let table = [(DEVICE_NODE_ID, *peer)];

            // The transport pump and the resolver live as long as the flow.
            let transport = pin!(matter.run(&crypto, &socket, &socket, NoNetwork));
            let resolver = pin!(fixed_resolver(matter, &table));
            let work = pin!(flow(
                matter,
                &crypto,
                address,
                *passcode,
                None,
                args.endpoint
            ));

            match select3(transport, resolver, work).await {
                Either3::First(result) => stopped_early("transport", result),
                Either3::Second(never) => never,
                Either3::Third(result) => result,
            }
        }
        Mode::Ble {
            code,
            ssid,
            passphrase,
        } => {
            let (passcode, filter) = parse_setup_code(code)?;

            let connection = Connection::system().await.map_err(|e| {
                error!("system D-Bus: {e}");
                ErrorCode::NoNetworkInterface
            })?;

            info!("scanning BLE for {filter:?}");
            let peer = scan(
                &connection,
                None,
                &filter,
                Some(SCAN_TIMEOUT_SECS),
                |address, _advertisement| Some(address),
            )
            .await?;
            info!("found the device over BLE at {peer}");

            let btp = &*BTP.uninit().init_with(Btp::init());

            // PASE runs over BTP, CASE and everything after it over UDP.
            let send = ChainedNetwork::new(|address: &Address| address.is_btp(), btp, &socket);
            let recv = ChainedNetwork::new(|address: &Address| address.is_btp(), btp, &socket);

            let transport = pin!(matter.run(&crypto, send, recv, NoNetwork));
            let central = pin!(run_central(&connection, None, peer, btp));
            let wifi = Wifi { ssid, passphrase };
            let work = pin!(async {
                let work = pin!(flow(
                    matter,
                    &crypto,
                    Address::Btp(peer),
                    passcode,
                    Some(wifi),
                    args.endpoint,
                ));
                let resolver = pin!(mdns_resolver(matter));
                match select(work, resolver).await {
                    Either::First(result) => result,
                    Either::Second(result) => stopped_early("mDNS resolver", result),
                }
            });

            // The BLE link drops once the device has joined Wi-Fi: from there
            // on the flow only needs the transport.
            let mut transport = transport;
            let mut work = work;
            match select3(&mut transport, central, &mut work).await {
                Either3::First(result) => stopped_early("transport", result),
                Either3::Second(result) => {
                    info!("BLE link closed: {result:?}");
                    match select(transport, work).await {
                        Either::First(result) => stopped_early("transport", result),
                        Either::Second(result) => result,
                    }
                }
                Either3::Third(result) => result,
            }
        }
    }
}

fn stopped_early(what: &str, result: Result<(), Error>) -> Result<(), Error> {
    error!("{what} stopped early: {result:?}");
    Err(ErrorCode::NoExchange.into())
}

/// The passcode and the BLE/mDNS discovery filter a setup code describes.
fn parse_setup_code(code: &str) -> Result<(u32, CommissionableFilter), Error> {
    if code.starts_with("MT:") {
        let mut buf = [0u8; 256];
        let payload = QrPayload::parse(code, &mut buf)?;
        Ok((
            payload.passcode(),
            CommissionableFilter::for_qr_code(&payload),
        ))
    } else {
        let payload = QrPayload::parse_pairing_code(code)?;
        Ok((
            payload.passcode(),
            CommissionableFilter::for_pairing_code(&payload),
        ))
    }
}

async fn flow<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    address: Address,
    passcode: u32,
    wifi: Option<Wifi<'_>>,
    endpoint: u16,
) -> Result<(), Error> {
    let fab_idx = commission(matter, crypto, address, passcode, wifi).await?;

    // G1/G4: absolute targets with a transition, then read the level back.
    for (level, tenths) in [(64u8, 10u16), (200, 20), (2, 20)] {
        let started = std::time::Instant::now();
        with_timeout(move_to_level(
            matter, crypto, fab_idx, endpoint, level, tenths,
        ))
        .await?;
        info!(
            "MoveToLevelWithOnOff level={level} transition={tenths}ds acknowledged in {:?}",
            started.elapsed()
        );

        Timer::after(Duration::from_millis(u64::from(tenths) * 100 + 500)).await;

        let current = with_timeout(current_level(matter, crypto, fab_idx, endpoint)).await?;
        println!("matter-spike: level target={level} read={current:?}");
    }

    Ok(())
}

/// PASE, the commissioning steps up to `AddNOC`, the Wi-Fi network if the
/// device is not on one yet, then CASE and `CommissioningComplete`. Returns the
/// controller's fabric index.
async fn commission<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    address: Address,
    passcode: u32,
    wifi: Option<Wifi<'_>>,
) -> Result<NonZeroU8, Error> {
    // A root CA for this pairing only; it signs the two NOCs directly.
    let mut rcac_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut rcac_gen = RcacGenerator::new(&mut rcac_buf);
    let (rcac_priv, rcac) = rcac_gen.generate(crypto, FABRIC_ID, VALID_FOREVER)?;

    let controller_key = crypto.generate_secret_key()?;
    let mut csr_buf = [0u8; 256];
    let controller_csr = controller_key.csr(&mut csr_buf)?;
    let mut controller_key_canon = CanonPkcSecretKey::new();
    controller_key.write_canon(&mut controller_key_canon)?;

    let mut noc_buf = [0u8; MAX_CERT_TLV_AND_ASN1_LEN];
    let mut noc_generator = NocGenerator::create(rcac_priv.reference(), rcac, &[], &mut noc_buf)?;
    let controller_noc = noc_generator.generate(
        crypto,
        controller_csr,
        CONTROLLER_NODE_ID,
        &[],
        VALID_FOREVER,
    )?;

    let mut ipk = CanonAeadKey::new();
    crypto.rand()?.fill_bytes(ipk.access_mut());

    let fab_idx = matter.with_state(|state| {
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
    })?;

    let mut commissioner_buf = [0u8; MAX_CERT_TLV_LEN];
    let mut commissioner = Commissioner::new(
        matter,
        crypto,
        fab_idx,
        &mut noc_generator,
        &mut commissioner_buf,
    );

    let options = CommissionOptions {
        allow_test_attestation: true,
        ..CommissionOptions::default()
    };

    info!("phase 1: PASE and commissioning over PASE with {address}");
    let phase1 = with_timeout(commissioner.commission(
        address,
        passcode,
        &options,
        DEVICE_NODE_ID,
        VALID_FOREVER,
        &(),
    ))
    .await?;
    info!(
        "phase 1 ok: device fabric index {}, PASE session {}",
        phase1.fabric_index, phase1.pase_session_id
    );

    if let Some(wifi) = wifi {
        info!(
            "network commissioning: sending Wi-Fi network {:?}",
            wifi.ssid
        );
        let joined = with_timeout(join_wifi(matter, crypto, phase1.pase_session_id, &wifi)).await;
        if let Err(e) = joined {
            let _ = commissioner.disarm_fail_safe(phase1.pase_session_id).await;
            commissioner.end_pase(phase1.pase_session_id);
            return Err(e);
        }
        info!("network commissioning ok");
    }

    info!("phase 2: operational discovery, CASE, CommissioningComplete");
    with_timeout(commissioner.complete_via_case(&phase1, &())).await?;
    info!("phase 2 ok");

    Ok(fab_idx)
}

/// `AddOrUpdateWiFiNetwork` then `ConnectNetwork`, over the PASE session that
/// phase 1 left open.
async fn join_wifi<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    pase_session_id: u32,
    wifi: &Wifi<'_>,
) -> Result<(), Error> {
    let ssid = wifi.ssid.as_bytes();
    let passphrase = wifi.passphrase.as_bytes();

    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, pase_session_id)?;
    let handle = exchange
        .network_commissioning()
        .add_or_update_wi_fi_network(ROOT_ENDPOINT_ID, |request| {
            request
                .ssid(OctetStr::new(ssid))?
                .credentials(OctetStr::new(passphrase))?
                .breadcrumb(None)?
                .end()
        })
        .await?;
    let status = handle.response()?.networking_status()?;
    handle.complete().await?;
    if status != NetworkCommissioningStatusEnum::Success {
        error!("AddOrUpdateWiFiNetwork refused: {status:?}");
        return Err(ErrorCode::Failure.into());
    }

    // A device with a single radio answers this one, then leaves BLE to join.
    let exchange = Exchange::initiate_for_session(matter.transport(), crypto, pase_session_id)?;
    let handle = exchange
        .network_commissioning()
        .connect_network(ROOT_ENDPOINT_ID, |request| {
            request
                .network_id(OctetStr::new(ssid))?
                .breadcrumb(None)?
                .end()
        })
        .await?;
    let status = handle.response()?.networking_status()?;
    if let Err(e) = handle.complete().await {
        warn!("ConnectNetwork: no final acknowledgement ({e:?})");
    }
    if status != NetworkCommissioningStatusEnum::Success {
        error!("ConnectNetwork failed: {status:?}");
        return Err(ErrorCode::Failure.into());
    }

    Ok(())
}

async fn move_to_level<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    fab_idx: NonZeroU8,
    endpoint: u16,
    level: u8,
    transition_tenths: u16,
) -> Result<(), Error> {
    let exchange = Exchange::initiate(matter, crypto, fab_idx, DEVICE_NODE_ID).await?;

    exchange
        .level_control()
        .move_to_level_with_on_off(endpoint, |request| {
            request
                .level(level)?
                .transition_time(Nullable::some(transition_tenths))?
                .options_mask(Default::default())?
                .options_override(Default::default())?
                .end()
        })
        .await
}

async fn current_level<C: Crypto>(
    matter: &Matter<'_>,
    crypto: &C,
    fab_idx: NonZeroU8,
    endpoint: u16,
) -> Result<Option<u8>, Error> {
    let exchange = Exchange::initiate(matter, crypto, fab_idx, DEVICE_NODE_ID).await?;

    let level = exchange
        .level_control()
        .current_level_read(endpoint)
        .await?;
    Ok(level.into_option())
}

async fn with_timeout<T>(work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let work = pin!(work);
    let timeout = pin!(Timer::after(Duration::from_secs(STEP_TIMEOUT_SECS)));
    match select(work, timeout).await {
        Either::First(result) => result,
        Either::Second(_) => {
            error!("step timed out after {STEP_TIMEOUT_SECS}s");
            Err(ErrorCode::RxTimeout.into())
        }
    }
}

/// Answers operational mDNS resolve requests from a fixed table, for a device
/// whose address is already known.
async fn fixed_resolver(matter: &Matter<'_>, table: &[(u64, SocketAddrV6)]) -> ! {
    let responder = matter.transport().mdns_responder();

    loop {
        let service = responder.wait_resolve_request().await;

        let MatterRemoteService::Operational { node_id, .. } = &service else {
            continue;
        };
        let Some((_, address)) = table.iter().find(|(id, _)| id == node_id) else {
            continue;
        };

        let mut name = MatterString::<128>::new();
        service.instance_name(&mut name);

        deposit(matter, name.as_str(), address);
    }
}

/// Answers operational mDNS resolve requests by browsing `_matter._tcp` with
/// `mdns-sd`, the crate the daemon already announces itself with: rs-matter's
/// own responder, which wants port 5353 for itself, is never started.
async fn mdns_resolver(matter: &Matter<'_>) -> Result<(), Error> {
    let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| {
        error!("mDNS daemon: {e}");
        ErrorCode::NoNetworkInterface
    })?;
    let events = daemon.browse("_matter._tcp.local.").map_err(|e| {
        error!("mDNS browse: {e}");
        ErrorCode::NoNetworkInterface
    })?;

    let responder = matter.transport().mdns_responder();
    let mut wanted: Option<std::string::String> = None;
    let mut seen: Vec<(std::string::String, SocketAddrV6)> = Vec::new();

    loop {
        let request = pin!(responder.wait_resolve_request());
        let event = pin!(events.recv_async());

        match select(request, event).await {
            Either::First(service) => {
                let mut name = MatterString::<128>::new();
                service.instance_name(&mut name);
                info!("mDNS: looking for {name}");
                wanted = Some(name.as_str().to_ascii_lowercase());
            }
            Either::Second(Ok(mdns_sd::ServiceEvent::ServiceResolved(resolved))) => {
                let name = resolved.fullname.trim_end_matches('.').to_ascii_lowercase();
                for address in &resolved.addresses {
                    let mdns_sd::ScopedIp::V6(v6) = address else {
                        continue;
                    };
                    let address =
                        SocketAddrV6::new(*v6.addr(), resolved.port, 0, v6.scope_id().index);
                    info!("mDNS: {name} is at {address}");
                    seen.push((name.clone(), address));
                }
            }
            Either::Second(Ok(_)) => {}
            Either::Second(Err(e)) => {
                error!("mDNS browse ended: {e}");
                return Err(ErrorCode::NoNetworkInterface.into());
            }
        }

        if let Some(name) = &wanted {
            // Link-local first: it needs no router and is what Matter expects.
            let found = seen
                .iter()
                .filter(|(seen_name, _)| seen_name == name)
                .map(|(_, address)| address)
                .max_by_key(|address| address.ip().is_unicast_link_local());
            if let Some(address) = found {
                deposit(matter, name, address);
                wanted = None;
            }
        }
    }
}

fn deposit(matter: &Matter<'_>, instance_name: &str, address: &SocketAddrV6) {
    matter.transport().try_deposit_mdns_resolve(
        &MdnsRemoteService {
            instance_name: DottedName(instance_name),
            port: Some(address.port()),
            addrs: core::iter::once(IpAddr::V6(*address.ip())),
            txt: core::iter::empty::<(&str, &str)>(),
            scope_id: address.scope_id(),
        },
        &[],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // The example device of the Matter specification.
    #[test]
    fn reads_the_qr_payload() {
        let (passcode, filter) = parse_setup_code("MT:Y.K9042C00KA0648G00").unwrap();
        assert_eq!(passcode, 20202021);
        assert_eq!(filter.discriminator, Some(3840));
    }

    #[test]
    fn reads_the_manual_code() {
        let (passcode, filter) = parse_setup_code("3497-011-2332").unwrap();
        assert_eq!(passcode, 20202021);
        assert_eq!(filter.short_discriminator, Some(15));
        assert_eq!(filter.discriminator, None);
    }

    #[test]
    fn refuses_a_code_with_a_wrong_check_digit() {
        assert!(parse_setup_code("34970112331").is_err());
    }
}
