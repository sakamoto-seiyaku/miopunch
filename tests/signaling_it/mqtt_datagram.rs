use crate::common::mqtt_broker::Broker;
use std::time::Duration;

#[tokio::test]
#[ignore = "quarantine: assumes overlapping MQTT driver generations"]
async fn retiring_a_binding_cannot_write_the_next_generations_diagnostics() {
    use miopunch_native_probe::mqtt_transport::{MqttTransport, Traffic};
    use std::sync::Arc;

    let broker = Broker::new().await;
    let traffic = Arc::new(Traffic::default());
    let transport = MqttTransport::new(broker.address, traffic.clone());
    let first = transport.bind_datagrams().unwrap();
    transport.wait_ready().await.unwrap();
    let first_route = transport.route().unwrap();
    assert_eq!(first.local_addresses().len(), 1);
    drop(first);
    // Rebind immediately, before the old driver's graceful drain finishes.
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
    .expect("the old MQTT session should drain while the new route stays active");
    let report = traffic.snapshot();
    assert_eq!(report["generation"], 2);
    assert_eq!(report["protocol"]["withdraw_ms"], serde_json::Value::Null);
    assert_eq!(report["protocol"]["unsubscribe_sent"], false);
    assert_eq!(report["protocol"]["disconnect_sent"], false);
    assert_eq!(report["queued_packets"], 0);
    drop(second);
    tokio::time::timeout(Duration::from_secs(2), transport.wait_driver_closed())
        .await
        .expect("the new MQTT driver should stop on drop")
        .unwrap();
    broker.close().await;
}
