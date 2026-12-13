fn main() {
    // Optional public OAuth token-exchange proxy URL (never an OAuth client secret).
    println!("cargo:rerun-if-env-changed=RHM_GDRIVE_OAUTH_PROXY_URL");
}
