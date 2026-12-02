//! Commissioning of a factory-fresh dimmer over Bluetooth LE.
//!
//! The dimmer is found by the discriminator of its setup code, PASE and the
//! first commissioning steps run over BTP, the Wi-Fi network is handed over,
//! then the dimmer leaves Bluetooth and is found again on the network for
//! CASE. BlueZ must be up with LE enabled for the duration: that window is
//! the caller's to open and close.

use core::pin::pin;

use std::net::UdpSocket;

use rs_matter::crypto::Crypto;
use rs_matter::error::ErrorCode;
use rs_matter::transport::network::btp::bluez::{run_central, scan};
use rs_matter::transport::network::btp::Btp;
use rs_matter::transport::network::mdns::CommissionableFilter;
use rs_matter::transport::network::{Address, ChainedNetwork, NoNetwork};
use rs_matter::utils::futures::{select, select3, Either, Either3};
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::utils::zbus::Connection;

use crate::actor::{commission, guarded, resolver, Active, Ctx, Failure};
use crate::{store, PairRequest};

/// How long the dimmer is looked for over Bluetooth LE.
const SCAN_SECS: u16 = 60;
const CONNECT_SECS: u64 = 15;

pub(crate) async fn pair<C: Crypto>(
    ctx: &Ctx<'_, C>,
    socket: &async_io::Async<UdpSocket>,
    request: &PairRequest,
    passcode: u32,
    filter: &CommissionableFilter,
    btp: &mut Option<&'static Btp>,
) -> Result<Active, Failure> {
    // Checked before anything is asked of the dimmer.
    let Some(wifi) = &request.wifi else {
        return Err(Failure::new("wifi_credentials_unavailable"));
    };

    let connection = guarded(ctx.shared, CONNECT_SECS, async {
        Connection::system().await.map_err(|error| Failure::of("ble_unavailable", error))
    })
    .await
    .map_err(|failure| match failure.code {
        "dimmer_pairing_timeout" => Failure::new("ble_unavailable"),
        _ => failure,
    })?;

    ctx.shared.stage("scanning");
    let peer = guarded(ctx.shared, u64::from(SCAN_SECS) + 5, async {
        scan(&connection, None, filter, Some(SCAN_SECS), |address, _advertisement| Some(address))
            .await
            // BlueZ not answering is not a dimmer that stays silent.
            .map_err(|error| match error.code() {
                ErrorCode::DBusError => Failure::of("ble_unavailable", error),
                _ => Failure::of("dimmer_not_found", error),
            })
    })
    .await
    .map_err(|failure| match failure.code {
        "dimmer_pairing_timeout" => Failure::new("dimmer_not_found"),
        _ => failure,
    })?;

    // One BTP state for the life of the thread, cleared between pairings.
    let btp: &'static Btp = match btp {
        Some(btp) => {
            btp.reset();
            btp
        }
        None => btp.insert(Box::leak(Box::<Btp>::new_uninit()).init_with(Btp::init())),
    };

    // PASE runs over BTP, CASE and everything after it over UDP.
    let send = ChainedNetwork::new(|address: &Address| address.is_btp(), btp, socket);
    let recv = ChainedNetwork::new(|address: &Address| address.is_btp(), btp, socket);

    let mut transport = pin!(ctx.matter.run(ctx.crypto, send, recv, NoNetwork));
    let central = pin!(run_central(&connection, None, peer, btp));
    let mut work = pin!(async {
        let work = pin!(commission(ctx, Address::Btp(peer), passcode, Some(wifi), request.endpoint));
        let resolver = pin!(resolver(ctx));
        match select(work, resolver).await {
            Either::First(result) => result,
            Either::Second(never) => never,
        }
    });

    // The Bluetooth link drops once the dimmer has joined the Wi-Fi: from
    // there on the pairing only needs the network.
    let result = match select3(&mut transport, central, &mut work).await {
        Either3::First(result) => Err(Failure::of("dimmer_pairing_failed", result)),
        Either3::Second(_) => match select(transport, work).await {
            Either::First(result) => Err(Failure::of("dimmer_pairing_failed", result)),
            Either::Second(result) => result,
        },
        Either3::Third(result) => result,
    };

    result.inspect(|active| {
        let _ = store::save(&ctx.shared.config.state_path, &active.stored);
    })
}
