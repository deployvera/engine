# Default hostnames of customer apps: a separate apex domain

Design, 2026-12-20. **Future plan only:** the founder decided not to buy a separate domain for now
(2026-12-20); customer apps keep `*.apps.deployvera.com`. Nothing here is built or bought.

## Why

Customer apps currently get `<name>.apps.deployvera.com`, under the domain the panel and the
marketing site use. A separate registrable domain, **listed on the Public Suffix List** (as `fly.dev`,
`onrender.com`, `up.railway.app` and `vercel.app` are; `deployvera.com` is not), gives:

- **cookie and site isolation** between customer apps and the panel: browsers treat each
  `<name>.<apex>` as its own site, so one app cannot set cookies for another or for the panel;
- **reputation isolation**: if one customer's app is abusive, blocklists and browser warnings land on
  the apex, not on the domain that holds the panel and the marketing site;
- **less noise in Google Search Console** of our own domain property: customer apps' 404s no longer
  appear there.

Customer apps are **not** given `noindex`: a customer may want the default hostname indexed.

## Plan

1. Founder picks and registers the apex (candidates below). It is not registered by anyone else's
   hand and not by this repository's automation.
2. Submit it to the Public Suffix List (a pull request to the PSL repository with a `_psl` DNS TXT
   record proving ownership). It takes weeks to reach browsers, so this is done before the first free
   app moves, not after.
3. DNS: a wildcard record for the apex pointing at the edge. No wildcard certificate is needed:
   certificates are issued per name on demand after the permission endpoint approves it
   ([operations.md](operations.md) section 5).
4. `api` (3f) gives **new** workloads on the engine `<name>.<apex>` as the default host. Workloads
   already on `*.apps.deployvera.com` keep that host through the cutover and are not changed for
   customers; a workload may carry both hosts (several hosts per workload already work). Custom
   domains are unaffected.
5. The engine needs no code for this beyond what exists (several hosts per workload, on-demand
   certificates). Its host validation, however, must refuse a wildcard host whose parent is a public
   suffix or overlaps another workload's host ([security-review.md](security-review.md), finding 1);
   that fix comes first.

## Candidate names (availability not checked at a registrar; a DNS lookup found no delegation for the first three)

| Candidate | Note |
|---|---|
| `dvera.app` | short, brand-linked, `.app` is HTTPS-only in browsers (HSTS preload), which suits customer apps |
| `deployvera.app` | same brand, easiest to recognise; reputation isolation still holds because it is a separate registrable domain |
| `veraapps.dev` | descriptive, `.dev` is also HTTPS-only |

The second-level name `vera-apps.com` is already delegated to someone else.
