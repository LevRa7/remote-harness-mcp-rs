fn main() {
    println!("cargo:rerun-if-env-changed=RHM_GDRIVE_CLIENT_ID");
    println!("cargo:rerun-if-env-changed=RHM_GDRIVE_CLIENT_SECRET");
    println!("cargo:rerun-if-env-changed=RHM_REQUIRE_GDRIVE_OAUTH");

    if std::env::var("RHM_REQUIRE_GDRIVE_OAUTH").as_deref() == Ok("1") {
        let has_id = std::env::var("RHM_GDRIVE_CLIENT_ID")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        let has_secret = std::env::var("RHM_GDRIVE_CLIENT_SECRET")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if !has_id || !has_secret {
            panic!(
                "RHM_REQUIRE_GDRIVE_OAUTH=1 requires non-empty RHM_GDRIVE_CLIENT_ID and RHM_GDRIVE_CLIENT_SECRET"
            );
        }
    }
}
