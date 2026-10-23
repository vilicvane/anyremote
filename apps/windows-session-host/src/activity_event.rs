// Fixed private name shared by the coordinator, provider and interactive host.
// Callers validate the immutable run identity before opening this object.
pub fn name(run_id: &str, generation: u64) -> String {
    format!("Global\\AnyRemote.Session.{run_id}.{generation}.InputActivity")
}
