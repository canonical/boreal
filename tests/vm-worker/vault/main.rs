use boreal_sdk::{secret::SecretBytes, worker};
use temporalio_macros::activities;
use temporalio_sdk::{
    WorkerOptions,
    activities::{ActivityContext, ActivityError},
};

struct Vault;

#[activities]
impl Vault {
    #[activity(definition = lab_worker::VerifyFixtureToken)]
    #[allow(dead_code)] // Callers use the shared definition, not the implementation marker.
    fn verify_fixture_token(_ctx: ActivityContext) -> Result<(), ActivityError> {
        let expected = match std::env::var("TEMPORAL_NAMESPACE").as_deref() {
            Ok("alice") => b"nineteen-byte-token".as_slice(),
            Ok("bob") => b"fixture-bob-token".as_slice(),
            _ => return Err(std::io::Error::other("unknown fixture vault").into()),
        };
        match SecretBytes::read("api_tok") {
            Ok(token) if token.expose_bytes() == expected => Ok(()),
            _ => Err(std::io::Error::other("fixture token validation failed").into()),
        }
    }
}

#[tokio::main]
async fn main() -> worker::Result<()> {
    worker::run("vault", |queue| {
        Ok(WorkerOptions::new(queue).register_activities(Vault).build())
    })
    .await
}
