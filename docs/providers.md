# Provider plugins

Everything that depends on a hosting provider sits behind a small interface, so the core runs
on any Linux servers and others can add their own provider. The defaults need nothing but
WireGuard and ordinary DNS.

| Concern | Default | Provider-specific implementations (examples) |
|---|---|---|
| Node-to-node network | WireGuard mesh | the provider's private VLAN |
| Stable public address for the edge | a single edge IP, optionally two edges with two DNS A records | a provider's floating/failover IP, VRRP |
| DNS records | none needed when wildcard records point at the edge | a DNS provider's API |
| Server provisioning | none (servers are added by hand) | a provider's API |

Status: design only. There is no provider-specific code in the repository, so no interface has
been written yet; the first one (a floating-IP interface for the edge) is added together with its
first implementation, not before.
