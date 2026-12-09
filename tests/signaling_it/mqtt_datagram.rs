use crate::common::mqtt_broker::Broker;
use std::time::Duration;

#[tokio::test(flavor = "current_thread")]
async fn retiring_a_binding_cannot_write_the_next_generations_diagnostics() {
    use miopunch_native_probe::mqtt_transport::{MqttTransport, Traffic};
    use std::io::ErrorKind;
    use std::sync::Arc;

    let broker = Broker::new().await;
    let traffic = Arc::new(Traffic::default());
    let transport = MqttTransport::new(broker.address, traffic.clone());
    let first = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    let first_route = transport.route().unwrap();
    let first_addresses = first.local_addresses();
    assert_eq!(first_addresses.len(), 1);
    first
        .send(&first_addresses[0], b"retiring datagram")
        .await
        .unwrap();
    assert_eq!(traffic.snapshot()["queued_packets"], 1);

    // Drop withdraws the route synchronously; the driver can't finish until we yield.
    drop(first);
    let error = transport
        .bind_datagrams()
        .err()
        .expect("rebinding must wait for the old MQTT driver");
    assert_eq!(error.kind(), ErrorKind::WouldBlock);
    assert_eq!(error.to_string(), "previous MQTT driver is still stopping");
    tokio::time::timeout(Duration::from_secs(2), transport.wait_driver_closed())
        .await
        .expect("the old MQTT driver should stop on drop")
        .unwrap();
    let retired = traffic.snapshot();
    assert_eq!(retired["generation"], 1);
    assert_eq!(retired["driver_active"], 0);
    assert!(retired["protocol"]["withdraw_ms"].is_u64(), "{retired}");
    assert_eq!(retired["protocol"]["unsubscribe_sent"], true);
    assert_eq!(retired["protocol"]["disconnect_sent"], true);
    assert_eq!(retired["queued_packets"], 0);
    assert_eq!(retired["queue_peak"], 1);

    let second = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    assert_ne!(first_route, transport.route().unwrap());
    assert_eq!(second.local_addresses().len(), 1);
    tokio::time::timeout(Duration::from_secs(2), async {
        while broker.active() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("only the new MQTT session should remain active");
    let report = traffic.snapshot();
    assert_eq!(report["generation"], 2);
    assert_eq!(report["driver_active"], 1);
    assert_eq!(report["protocol"]["withdraw_ms"], serde_json::Value::Null);
    assert_eq!(report["protocol"]["unsubscribe_sent"], false);
    assert_eq!(report["protocol"]["disconnect_sent"], false);
    assert_eq!(report["protocol"]["failure"], serde_json::Value::Null);
    assert_eq!(report["queued_packets"], 0);
    assert_eq!(report["queue_peak"], 0);
    assert_eq!(report["rx_queue_peak"], 0);
    drop(second);
    tokio::time::timeout(Duration::from_secs(2), transport.wait_driver_closed())
        .await
        .expect("the new MQTT driver should stop on drop")
        .unwrap();
    broker.close().await;
}
