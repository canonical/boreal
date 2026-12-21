use boreal_sdk::schema;

fn main() {
    if let Err(err) = schema::emit(&[
        schema::Worker::from_exports(
            "greet",
            vec![
                schema::Workflow::of::<lab_worker::DemoWorkflow>(
                    "greet",
                    "Run durable greeting or child workflow",
                )
                .with_input_candidates("name", "list-names"),
                schema::Workflow::of::<lab_worker::ListNamesWorkflow>(
                    "list-names",
                    "List fixture names",
                ),
            ],
        )
        .with_default_workflow("greet"),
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
