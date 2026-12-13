//! BLE Nordic UART Service (NUS) peripheral transport for ESP32-C3.
//!
//! Exposes standard NUS UUIDs (`6e400001-...`, RX `6e400002-...`, TX `6e400003-...`)
//! over `esp-radio` + `trouble-host` and bridges GATT writes/notifications into a
//! non-blocking [`ByteStream`] so `mirui-live`'s `CobsLink` works unchanged.

use core::cell::RefCell;
use core::future::poll_fn;
use core::sync::atomic::{AtomicU32, Ordering};
use core::task::{Poll, Waker};

use critical_section::Mutex;
use embassy_futures::join::join;
use embassy_futures::select::select;
use embassy_time::{Duration, Timer};
use esp_hal::peripherals::BT;
use esp_radio::ble::controller::BleConnector;
use mirui_live::wire::ByteStream;
use trouble_host::prelude::*;

/// Advertising / GAP device name (matches Studio's `{ namePrefix: 'mirui' }` filter).
pub const BLE_DEVICE_NAME: &str = "mirui-c3";

/// Nordic UART Service 128-bit UUID (`6e400001-b5a3-f393-e0a9-e50e24dcca9e`) in BLE little-endian order.
const NUS_SERVICE_UUID_LE: [u8; 16] = [
    0x9e, 0xca, 0xdc, 0x24, 0x0e, 0xe5, 0xa9, 0xe0, 0x93, 0xf3, 0xa3, 0xb5, 0x01, 0x00, 0x40, 0x6e,
];

const RX_RING_CAP: usize = 2048;
const TX_RING_CAP: usize = 2048;

struct Ring<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> Ring<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.len = 0;
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push_slice(&mut self, data: &[u8]) -> usize {
        let mut written = 0;
        for &b in data {
            if self.len == N {
                break;
            }
            self.buf[self.tail] = b;
            self.tail = (self.tail + 1) % N;
            self.len += 1;
            written += 1;
        }
        written
    }

    fn pop_slice(&mut self, out: &mut [u8]) -> usize {
        let mut read = 0;
        for slot in out.iter_mut() {
            if self.len == 0 {
                break;
            }
            *slot = self.buf[self.head];
            self.head = (self.head + 1) % N;
            self.len -= 1;
            read += 1;
        }
        read
    }
}

struct BleQueues {
    rx: Ring<RX_RING_CAP>,
    tx: Ring<TX_RING_CAP>,
    tx_waker: Option<Waker>,
}

impl BleQueues {
    const fn new() -> Self {
        Self {
            rx: Ring::new(),
            tx: Ring::new(),
            tx_waker: None,
        }
    }

    fn wake_tx(&mut self) {
        if let Some(w) = self.tx_waker.take() {
            w.wake();
        }
    }
}

static BLE_QUEUES: Mutex<RefCell<BleQueues>> = Mutex::new(RefCell::new(BleQueues::new()));
static BLE_CONNECTION: AtomicU32 = AtomicU32::new(0);

/// Zero while disconnected. Each new central starts a separate byte stream.
pub fn connection_id() -> u32 {
    BLE_CONNECTION.load(Ordering::Relaxed)
}

fn push_rx(data: &[u8]) {
    critical_section::with(|cs| {
        BLE_QUEUES.borrow_ref_mut(cs).rx.push_slice(data);
    });
}

fn wake_tx() {
    critical_section::with(|cs| {
        BLE_QUEUES.borrow_ref_mut(cs).wake_tx();
    });
}

fn reset_queues() {
    critical_section::with(|cs| {
        let mut q = BLE_QUEUES.borrow_ref_mut(cs);
        q.rx.clear();
        q.tx.clear();
        q.wake_tx();
    });
}

/// Non-blocking [`ByteStream`] view over the background BLE NUS peripheral task.
#[derive(Default)]
pub struct BleNusStream;

impl BleNusStream {
    pub const fn new() -> Self {
        Self
    }
}

impl ByteStream for BleNusStream {
    type Error = ();

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        Ok(critical_section::with(|cs| {
            BLE_QUEUES.borrow_ref_mut(cs).rx.pop_slice(buf)
        }))
    }

    fn write_nonblocking(&mut self, data: &[u8]) -> Result<usize, ()> {
        if connection_id() == 0 {
            return Err(());
        }
        let written = critical_section::with(|cs| {
            let mut q = BLE_QUEUES.borrow_ref_mut(cs);
            let n = q.tx.push_slice(data);
            if n > 0 {
                q.wake_tx();
            }
            n
        });
        Ok(written)
    }
}

#[gatt_server(connections_max = 1)]
struct MiruiGattServer {
    nus: NusService,
}

#[gatt_service(uuid = "6e400001-b5a3-f393-e0a9-e50e24dcca9e")]
struct NusService {
    /// Host -> Device write channel (arbitrary ATT payload read via `WriteEvent::with_data`).
    #[characteristic(
        uuid = "6e400002-b5a3-f393-e0a9-e50e24dcca9e",
        write,
        write_without_response
    )]
    rx: [u8; 1],
    /// Device -> Host notify channel (sent via `notify_raw` up to negotiated ATT MTU - 3).
    #[characteristic(uuid = "6e400003-b5a3-f393-e0a9-e50e24dcca9e", notify)]
    tx: [u8; 1],
}

type BleController<'d> = ExternalController<BleConnector<'d>, 10>;

/// Background Embassy task driving the ESP32-C3 BLE controller, advertising, and NUS GATT server.
#[embassy_executor::task]
pub async fn ble_task(bt: BT<'static>) {
    let connector = match BleConnector::new(bt, Default::default()) {
        Ok(c) => c,
        Err(_) => return,
    };
    let controller: BleController<'_> = ExternalController::new(connector);

    let mut resources: HostResources<BleController<'_>, DefaultPacketPool, 1, 2> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let server = match MiruiGattServer::new_default(BLE_DEVICE_NAME) {
        Ok(s) => s,
        Err(_) => return,
    };

    let mut adv_data = [0u8; 31];
    let adv_len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteServiceUuids128(&[NUS_SERVICE_UUID_LE]),
        ],
        &mut adv_data,
    )
    .unwrap_or(0);

    let mut scan_data = [0u8; 31];
    let scan_len = AdStructure::encode_slice(
        &[AdStructure::CompleteLocalName(BLE_DEVICE_NAME.as_bytes())],
        &mut scan_data,
    )
    .unwrap_or(0);

    let adv_params = AdvertisementParameters {
        interval_min: Duration::from_millis(50),
        interval_max: Duration::from_millis(100),
        ..Default::default()
    };

    let peripheral_loop = async {
        let mut connection = 0_u32;
        loop {
            BLE_CONNECTION.store(0, Ordering::Relaxed);
            reset_queues();

            let adv = Advertisement::ConnectableScannableUndirected {
                adv_data: &adv_data[..adv_len],
                scan_data: &scan_data[..scan_len],
            };

            let advertiser = match peripheral.advertise(&adv_params, adv).await {
                Ok(a) => a,
                Err(_) => {
                    Timer::after_millis(200).await;
                    continue;
                }
            };

            let raw_conn = match advertiser.accept().await {
                Ok(c) => c,
                Err(_) => continue,
            };

            let conn = match raw_conn.with_attribute_server(&server) {
                Ok(c) => c,
                Err(_) => continue,
            };

            connection = connection.wrapping_add(1).max(1);
            BLE_CONNECTION.store(connection, Ordering::Relaxed);
            let rx_handle = server.nus.rx.handle;

            let conn_param_upgrade = async {
                // Wait briefly for GATT discovery + MTU negotiation, then negotiate BLE 5.0
                // high-throughput link parameters: 251B DLE, 2M PHY, and Apple-compliant 15..30 ms interval.
                Timer::after_millis(120).await;
                let _ = conn.raw().update_data_length(&stack, 251, 2120).await;
                let _ = conn.raw().set_phy(&stack, PhyKind::Le2M).await;
                let fast_params = RequestedConnParams {
                    min_connection_interval: Duration::from_millis(15),
                    max_connection_interval: Duration::from_millis(30),
                    max_latency: 0,
                    min_event_length: Duration::from_millis(0),
                    max_event_length: Duration::from_millis(0),
                    supervision_timeout: Duration::from_secs(4),
                };
                let _ = conn
                    .raw()
                    .update_connection_params(&stack, &fast_params)
                    .await;
            };

            let gatt_loop = async {
                loop {
                    match conn.next().await {
                        GattConnectionEvent::Disconnected { .. } => break,
                        GattConnectionEvent::Gatt { event } => match event {
                            GattEvent::Write(e) if e.handle() == rx_handle => {
                                e.with_data(|_off, data| push_rx(data));
                                if let Ok(reply) = e.accept_unprocessed() {
                                    reply.send().await;
                                }
                            }
                            other => {
                                if let Ok(reply) = other.accept() {
                                    reply.send().await;
                                }
                                // Client may have just enabled CCCD notifications on `tx`.
                                wake_tx();
                            }
                        },
                        _ => {}
                    }
                }
            };

            let tx_loop = async {
                let mut chunk = [0u8; 244];
                loop {
                    let n = poll_fn(|cx| {
                        if !server.nus.tx.should_notify(&conn) {
                            critical_section::with(|cs| {
                                BLE_QUEUES.borrow_ref_mut(cs).tx_waker = Some(cx.waker().clone());
                            });
                            return Poll::Pending;
                        }
                        let max_chunk = (conn.raw().att_mtu() as usize)
                            .saturating_sub(3)
                            .clamp(20, chunk.len());
                        let popped = critical_section::with(|cs| {
                            let mut q = BLE_QUEUES.borrow_ref_mut(cs);
                            if q.tx.is_empty() {
                                q.tx_waker = Some(cx.waker().clone());
                                0
                            } else {
                                q.tx.pop_slice(&mut chunk[..max_chunk])
                            }
                        });
                        if popped > 0 {
                            Poll::Ready(popped)
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;

                    if server
                        .nus
                        .tx
                        .notify_raw(&conn, &chunk[..n], false)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            };

            let _ = select(gatt_loop, join(tx_loop, conn_param_upgrade)).await;
            BLE_CONNECTION.store(0, Ordering::Relaxed);
            reset_queues();
        }
    };

    let _ = join(runner.run(), peripheral_loop).await;
}
