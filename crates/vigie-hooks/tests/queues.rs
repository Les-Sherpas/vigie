//! `publish_all`: every configured queue is handed the event once, in channel order, each answering for itself.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use vigie_core::Env;
use vigie_core::config::{Amqp, Delivery, Redis, Sqs};
use vigie_hooks::queues::{Message, any, publish_all};

fn message() -> Message {
    Message {
        id: "01HX".to_owned(),
        kind: "todo.closed".to_owned(),
        body: "{}".to_owned(),
    }
}

#[test]
fn a_queue_is_configured_when_any_channel_is() {
    assert!(!any(&Delivery::default()));
    for delivery in [
        Delivery {
            amqp: Some(Amqp::default()),
            ..Delivery::default()
        },
        Delivery {
            sqs: Some(Sqs::default()),
            ..Delivery::default()
        },
        Delivery {
            redis: Some(Redis::default()),
            ..Delivery::default()
        },
    ] {
        assert!(any(&delivery));
    }
}

#[tokio::test]
async fn each_configured_channel_answers_for_itself_in_amqp_sqs_redis_order() {
    let delivery = Delivery {
        amqp: Some(Amqp {
            url: "http://not-amqp.invalid/".to_owned(),
            ..Amqp::default()
        }),
        sqs: Some(Sqs {
            queue_url: "http://sqs.invalid/0/q".to_owned(),
            ..Sqs::default()
        }),
        redis: Some(Redis {
            url: "rediss://secure.invalid".to_owned(),
            ..Redis::default()
        }),
        ..Delivery::default()
    };
    let done = publish_all(&Env::empty(), &delivery, &message()).await;
    let names: Vec<&str> = done.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["amqp", "sqs", "redis"]);
    let amqp = done[0].1.as_ref().unwrap_err();
    assert!(
        amqp.starts_with("amqp http://not-amqp.invalid/: bad url"),
        "{amqp}"
    );
    assert_eq!(
        done[1].1.as_ref().unwrap_err(),
        "sqs: AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are not set"
    );
    assert!(done[2].1.as_ref().unwrap_err().contains("TLS"));
}

#[tokio::test]
async fn an_unconfigured_channel_is_not_attempted() {
    let delivery = Delivery {
        redis: Some(Redis {
            url: "rediss://secure.invalid".to_owned(),
            ..Redis::default()
        }),
        ..Delivery::default()
    };
    let done = publish_all(&Env::empty(), &delivery, &message()).await;
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].0, "redis");
    assert_eq!(
        publish_all(&Env::empty(), &Delivery::default(), &message())
            .await
            .len(),
        0
    );
}
