use boreal_sdk::schema;

fn main() {
    if let Err(err) = schema::emit(&[
        schema::Worker::new::<lab_worker::DemoInput>(
            "greet",
            "DemoWorkflow",
            "Run durable greeting or child workflow",
        ),
        schema::Worker::new::<lab_worker::DemoInput>(
            "count",
            "CountWorkflow",
            "Count Unicode scalar values",
        ),
        schema::Worker::new::<lab_worker::messages::MessageState>(
            "messages",
            "MessageWorkflow",
            "Wait for a finish signal while serving queries and updates",
        ),
    ]) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
