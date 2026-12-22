use crate::daemon::client::DaemonClient;
use crate::error::Result;

pub async fn run(session: &str) -> Result<()> {
    fix_model(&DaemonClient::connect().await?, session).await
}

pub(crate) async fn fix_model(client: &DaemonClient, session: &str) -> Result<()> {
    if client.fix_model(session).await? {
        println!(
            "Session {session} stops its current work and drafts a changed Quint model for your review. The written code is kept."
        );
    } else {
        println!(
            "Saved for session {session}. Run `cruise run {session}` to draft a changed Quint model for your review. The written code is kept."
        );
    }
    Ok(())
}
