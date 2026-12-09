use rs_matter::transport::network::mdns::astro::AstroMdns;

/// The mDNS responder handed to the Matter stack: the OS one (Bonjour on
/// macOS, Avahi's dns_sd compatibility layer on Linux) via `astro-dnssd`.
pub fn create_mdns() -> AstroMdns {
    AstroMdns::new()
}
