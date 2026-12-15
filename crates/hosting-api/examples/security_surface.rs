//! Attack-surface report generator for `hosting-api`.
//!
//! Statically reads the router construction in `src/lib.rs`, builds the
//! entry-point inventory, crosses it with the unauthenticated matrix, and
//! derives blast-radius and minimum-attack-path reads from the exposure
//! graph (`sec-inventory` bridge) plus a modeled deployment graph
//! (`sec-graph`).
//!
//! Regenerate the committed artifact:
//!
//! ```sh
//! cargo run -p hosting-api --example security_surface -- --write
//! ```
//!
//! The drift gate in `tests/security_surface.rs` fails when
//! `docs/SECURITY-SURFACE.md` no longer matches the router.
//!
//! # Extraction assumptions
//!
//! - A1 (internet-facing): `/healthz`, `/readyz`, and `/metrics` are
//!   loopback probes and scrapes, so they are not internet-facing; every
//!   `/api` route is, because the edge proxy is the only path to the
//!   listener. If the proxy forwards the health surface too, flip
//!   [`internet_facing`]: the matrix then adds three High findings.
//! - A2 (auth source): authentication comes from the `require_bearer`
//!   middleware for the `/api` group. The passkey group is deliberately
//!   outside it; its per-route in-handler checks are recorded in
//!   [`AUTH_OVERRIDES`] with the code that enforces them.
//! - A3 (route identity): routes are canonicalized by
//!   `sec_inventory::normalize_route`, so `/{tenant}` and `/{id}` both read
//!   `/{param}` in the matrix.
//! - A4 (deployment graph): the modeled attack graph is a hand-maintained
//!   map of the service topology. It is reviewed with the report; the
//!   route half is extracted, the topology half is declared.

#![allow(clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use sec_graph::{EdgeKind, NodeKind, TrustGraph, TypedEdge};
use sec_inventory::{
    exposure_graph, AuthKind, EntryPoint, Inventory, Method, SourceKind, UnauthenticatedMatrix,
};

/// sec-kit release this report is generated against (pinned `=0.1.0`
/// in `Cargo.toml`).
const SEC_KIT_VERSION: &str = "0.1.0";

/// In-handler authentication for routes outside the bearer middleware.
///
/// Every entry must be matched by exactly one served route; the generator
/// fails on a stale entry, so this table cannot drift silently.
const AUTH_OVERRIDES: &[(&str, &str, AuthKind, &str)] = &[
    (
        "POST",
        "/api/auth/passkey/register/begin",
        AuthKind::Optional,
        "bootstrap: the first credential may register anonymously; later registrations need a bearer token or an existing passkey session (`pk_register_begin` -> `may_register`)",
    ),
    (
        "POST",
        "/api/auth/passkey/register/finish",
        AuthKind::None,
        "no middleware and no in-handler identity check; bound to a challenge issued by register/begin",
    ),
    (
        "POST",
        "/api/auth/passkey/login/begin",
        AuthKind::None,
        "login must be reachable unauthenticated by design",
    ),
    (
        "POST",
        "/api/auth/passkey/login/finish",
        AuthKind::None,
        "login must be reachable unauthenticated by design",
    ),
    (
        "GET",
        "/api/auth/passkey/me",
        AuthKind::Required,
        "`X-Passkey-Session` enforced in the handler (`pk_me`)",
    ),
];

/// One extracted route+method+handler declaration.
#[derive(Debug, Clone)]
struct RouteDecl {
    /// Router variable the route was declared in.
    group: String,
    /// Full raw route as axum serves it.
    route: String,
    /// HTTP method.
    method: Method,
    /// Handler function.
    handler: String,
    /// Declared authentication.
    auth: AuthKind,
    /// Why the auth value differs from the middleware default.
    auth_note: Option<&'static str>,
}

/// A mounted router group: the optional mount prefix and the group name.
type Composition = Vec<(Option<String>, String)>;

/// The modeled attack graph: nodes, declared edges, and the trust graph.
type AttackModel = (Vec<(&'static str, NodeKind)>, Vec<Edge>, TrustGraph);

/// A router group declaration found in the source.
#[derive(Debug, Default)]
struct Group {
    name: String,
    bearer: bool,
    routes: Vec<(String, Vec<(Method, String)>)>,
}

/// Render the report without writing it.
///
/// # Errors
/// Returns a message when the router source cannot be read or parsed, a
/// route is declared twice, an auth override is stale, or a graph
/// construction fails.
#[must_use = "the rendered report is the point of the call"]
pub fn render() -> Result<String, String> {
    let source_path = router_source_path();
    let source = std::fs::read_to_string(&source_path)
        .map_err(|e| format!("read {}: {e}", source_path.display()))?;
    let (groups, composition) = extract_router(&source)?;
    let routes = served_routes(&groups, &composition)?;
    let inventory = build_inventory(&routes);
    let matrix = UnauthenticatedMatrix::cross(&inventory, internet_facing);
    let exposure = exposure_graph(&inventory).map_err(|e| format!("exposure graph: {e}"))?;
    let (model_nodes, model_edges, model_graph) = attack_model()?;

    let mut out = String::new();
    let mut emit = |line: String| out.push_str(&line);
    emit(format!(
        "# Security surface: hosting-api\n\n\
         Generated by `crates/hosting-api/examples/security_surface.rs` from the\n\
         router construction in `crates/hosting-api/src/lib.rs`, using sec-kit\n\
         {SEC_KIT_VERSION} (`sec-inventory` for the entry-point inventory and the\n\
         unauthenticated matrix, `sec-graph` for the attack-path reads). Do not\n\
         edit by hand; regenerate with\n\n\
         ```sh\n\
         cargo run -p hosting-api --example security_surface -- --write\n\
         ```\n\n\
         The drift gate (`crates/hosting-api/tests/security_surface.rs`) fails\n\
         when this file and the router disagree.\n\n"
    ));

    emit(String::from("## Extraction assumptions\n\n"));
    emit(String::from(
        "- A1: `/healthz`, `/readyz`, `/metrics` are loopback probes/scrapes and\n  \
         are not internet-facing; every `/api` route is (the edge proxy fronts\n  \
         it). If the proxy forwards the health surface, flip the predicate and\n  \
         the matrix adds three High findings.\n",
    ));
    emit(String::from(
        "- A2: auth is the `require_bearer` middleware for the `/api` group;\n  \
         passkey routes are outside it and carry in-handler checks, recorded\n  \
         per route below.\n",
    ));
    emit(String::from(
        "- A3: `sec_inventory::normalize_route` is the route identity, so\n  \
         `/{tenant}` and `/{id}` both read `/{param}`.\n",
    ));
    emit(String::from(
        "- A4: the deployment graph is declared (topology), the route table is\n  \
         extracted (code). Both are reviewed together.\n\n",
    ));

    emit(String::from("## Router groups\n\n"));
    emit(String::from(
        "| Group | Mount | Routes | Bearer middleware |\n",
    ));
    emit(String::from("|---|---|---|---|\n"));
    let mut mounted: BTreeMap<&str, &str> = BTreeMap::new();
    for (prefix, name) in &composition {
        mounted.insert(name.as_str(), prefix.as_deref().unwrap_or("/"));
    }
    let mut sorted_groups: Vec<&Group> = groups.iter().collect();
    sorted_groups.sort_by(|a, b| a.name.cmp(&b.name));
    for group in sorted_groups {
        let mount = mounted.get(group.name.as_str()).copied().unwrap_or("?");
        let count: usize = group.routes.iter().map(|(_, methods)| methods.len()).sum();
        emit(format!(
            "| `{}` | `{mount}` | {count} | {} |\n",
            group.name,
            if group.bearer { "yes" } else { "no" }
        ));
    }
    emit(String::from("\n"));

    emit(String::from("## Entry points\n\n"));
    emit(String::from(
        "| Route | Method | Auth | Group | Handler | Auth note |\n|---|---|---|---|---|---|\n",
    ));
    let mut sorted_routes: Vec<&RouteDecl> = routes.iter().collect();
    sorted_routes.sort_by(|a, b| {
        a.route
            .cmp(&b.route)
            .then_with(|| a.method.as_str().cmp(b.method.as_str()))
    });
    for decl in &sorted_routes {
        emit(format!(
            "| `{}` | {} | {} | `{}` | `{}` | {} |\n",
            decl.route,
            decl.method,
            auth_str(decl.auth),
            decl.group,
            decl.handler,
            decl.auth_note.unwrap_or("-")
        ));
    }
    emit(format!(
        "\n{} route+method pairs over {} distinct routes.\n\n",
        inventory.method_count(),
        inventory.len()
    ));

    emit(format!(
        "## Unauthenticated matrix (sec-inventory X-1)\n\n\
         Internet-facing entries: {} of {}; findings: {} of {} route+method \
         pairs ({} flagged entries).\n\n",
        matrix.internet_facing(),
        inventory.len(),
        matrix.findings(),
        matrix.methods_examined(),
        matrix.flagged_entries()
    ));
    emit(String::from(
        "| Route | Methods | Auth | Internet-facing | Finding |\n|---|---|---|---|---|\n",
    ));
    for row in matrix.rows() {
        let methods: Vec<&str> = row
            .entry()
            .methods()
            .iter()
            .map(sec_inventory::Method::as_str)
            .collect();
        let mut findings: Vec<String> = row
            .findings()
            .iter()
            .map(|f| format!("{} {}", f.method(), f.severity().as_str().to_uppercase()))
            .collect();
        findings.sort();
        emit(format!(
            "| `{}` | {} | {} | {} | {} |\n",
            row.entry().route(),
            methods.join(", "),
            auth_str(row.entry().auth()),
            if row.internet_facing() { "yes" } else { "no" },
            if findings.is_empty() {
                String::from("-")
            } else {
                findings.join("; ")
            }
        ));
    }
    emit(String::from("\n"));

    emit(String::from("## Exposure graph (sec-inventory bridge)\n\n"));
    emit(format!(
        "Nodes: {} ({} surfaces + {} entries); edges: {} (entry -> surface, \
         Exposure).\n\n",
        exposure.graph().node_count(),
        exposure.service_nodes().len(),
        exposure.entry_nodes().len(),
        exposure.graph().edge_count()
    ));
    emit(String::from(
        "| Surface | Blast radius | Fraction |\n|---|---|---|\n",
    ));
    let mut surfaces: Vec<&str> = Vec::new();
    for entry in inventory.entries() {
        let segment = entry
            .route()
            .split('/')
            .find(|part| !part.is_empty())
            .unwrap_or("root");
        if !surfaces.contains(&segment) {
            surfaces.push(segment);
        }
    }
    surfaces.sort_unstable();
    for surface in surfaces {
        if let Some(node) = exposure.service_node(surface) {
            let reach = exposure.blast_radius(node);
            emit(format!(
                "| `{surface}` | {} of {} nodes | {} |\n",
                reach.count(),
                reach.total(),
                fraction(reach.fraction())
            ));
        }
    }
    emit(String::from("\n"));

    emit(String::from("## Modeled attack graph (sec-graph)\n\n"));
    emit(String::from(
        "Node kinds: EntryPoint, Service, Credential, DataStore, Asset. Edge\n\
         kinds: Exposure (reachable surface), Trust (identity accepted),\n\
         Dependency (data or runtime read), Escalation (code execution).\n\
         Weights are traversal cost, not likelihood.\n\n",
    ));
    emit(String::from("| Node | Kind | k-core |\n|---|---|---|\n"));
    let cores = model_graph.k_core();
    for (id, (name, kind)) in model_nodes.iter().enumerate() {
        emit(format!(
            "| `{name}` | {} | {} |\n",
            node_kind(*kind),
            cores.get(id).copied().unwrap_or(0)
        ));
    }
    emit(format!(
        "\nDegeneracy (max core number): {}.\n\n",
        model_graph.degeneracy()
    ));
    emit(String::from(
        "| From | To | Kind | Weight | Rationale |\n|---|---|---|---|---|\n",
    ));
    for edge in &model_edges {
        let from_name = node_name(&model_nodes, edge.from);
        let to_name = node_name(&model_nodes, edge.to);
        emit(format!(
            "| `{from_name}` | `{to_name}` | {} | {} | {} |\n",
            edge_kind(edge.kind),
            edge.weight,
            edge.why
        ));
    }
    emit(String::from("\n"));

    emit(String::from("### Blast radius of sensitive nodes\n\n"));
    emit(String::from(
        "Reverse reachability: everything that can reach the node.\n\n\
         | Node | Kind | Reached | Fraction | Reachers |\n|---|---|---|---|---|\n",
    ));
    for &(node, label) in SENSITIVE {
        let (name, kind) = model_nodes
            .get(node)
            .copied()
            .unwrap_or(("?", NodeKind::Asset));
        debug_assert_eq!(name, label);
        let reach = model_graph.blast_radius(node);
        let reachers: Vec<&str> = reach
            .iter()
            .filter_map(|id| model_nodes.get(id).map(|(name, _)| *name))
            .collect();
        emit(format!(
            "| `{name}` | {} | {} of {} | {} | {} |\n",
            node_kind(kind),
            reach.count(),
            reach.total(),
            fraction(reach.fraction()),
            reachers.join(", ")
        ));
    }
    emit(String::from("\n"));

    emit(String::from(
        "### Minimum attack paths from the internet\n\n",
    ));
    emit(String::from(
        "Weighted shortest path from `internet` to each sensitive node.\n\n\
         | Target | Cost | Hops | Path |\n|---|---|---|---|\n",
    ));
    for &(node, _) in SENSITIVE {
        let Some(target) = model_graph.min_attack_path(&[INTERNET], &[node]) else {
            emit(format!(
                "| `{}` | unreachable | - | - |\n",
                node_name(&model_nodes, node)
            ));
            continue;
        };
        let vertices: Vec<&str> = target
            .vertices()
            .iter()
            .filter_map(|id| model_nodes.get(*id).map(|(name, _)| *name))
            .collect();
        emit(format!(
            "| `{}` | {} | {} | {} |\n",
            node_name(&model_nodes, node),
            target.cost(),
            target.hops(),
            vertices.join(" -> ")
        ));
    }
    Ok(out)
}

/// Node ids of the sensitive targets, paired with their names (the
/// blast-radius and path sections iterate this fixed order).
const SENSITIVE: &[(usize, &str)] = &[
    (10, "passkey_store"),
    (11, "api_token"),
    (13, "tenant_root"),
    (14, "job_store"),
    (15, "ledger_db"),
    (17, "backup_script"),
];

/// `internet` is node 0 in [`attack_model`].
const INTERNET: usize = 0;

/// The path of the router source, relative to this crate.
fn router_source_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs")
}

/// The committed artifact path, relative to this crate.
fn artifact_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/SECURITY-SURFACE.md")
}

/// A1: the edge proxy fronts `/api`; health and metrics are loopback
/// probes and scrapes. See the module header.
fn internet_facing(entry: &EntryPoint) -> bool {
    !matches!(entry.route(), "/healthz" | "/readyz" | "/metrics")
}

/// Parse the router construction: groups (`let x = Router::new()`) and
/// the composition (`merge`/`nest`) that mounts them.
fn extract_router(source: &str) -> Result<(Vec<Group>, Composition), String> {
    let mut groups: Vec<Group> = Vec::new();
    let mut composition: Composition = Vec::new();
    let mut current: Option<Group> = None;
    let mut composing = false;
    for line in source.lines() {
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim();
        if composing {
            if let Some(rest) = trimmed.strip_prefix(".merge(") {
                composition.push((None, rest.trim_end_matches(')').trim().to_string()));
            } else if let Some(rest) = trimmed.strip_prefix(".nest(") {
                let (prefix, group) = two_args(rest)?;
                composition.push((Some(prefix), group));
            }
            continue;
        }
        if indent == 8 && trimmed == "Router::new()" {
            if let Some(group) = current.take() {
                groups.push(group);
            }
            composing = true;
            continue;
        }
        if trimmed.starts_with("let ") && trimmed.contains("Router::new()") {
            if let Some(group) = current.take() {
                groups.push(group);
            }
            let name = trimmed
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .trim_end_matches(':')
                .to_string();
            current = Some(Group {
                name,
                ..Group::default()
            });
            continue;
        }
        if let Some(group) = current.as_mut() {
            if trimmed.contains("require_bearer") {
                group.bearer = true;
            }
            if let Some(rest) = trimmed.strip_prefix(".route(") {
                let (path, methods) = route_line(rest)?;
                group.routes.push((path, methods));
            }
        }
    }
    if let Some(group) = current.take() {
        groups.push(group);
    }
    if groups.is_empty() {
        return Err(String::from("no Router groups found in the source"));
    }
    if composition.is_empty() {
        return Err(String::from(
            "no merge/nest composition found in the source",
        ));
    }
    Ok((groups, composition))
}

/// Split `"/prefix", group_name)` into its two arguments.
fn two_args(rest: &str) -> Result<(String, String), String> {
    let rest = rest.trim();
    let quoted = rest
        .strip_prefix('"')
        .ok_or_else(|| format!("expected a quoted prefix in nest({rest})"))?;
    let end = quoted
        .find('"')
        .ok_or_else(|| format!("unterminated prefix in nest({rest})"))?;
    let prefix = quoted.get(..end).unwrap_or("").to_string();
    let group = quoted
        .get(end + 1..)
        .unwrap_or("")
        .trim()
        .trim_start_matches(',')
        .trim()
        .trim_end_matches(')')
        .trim()
        .to_string();
    if group.is_empty() {
        return Err(format!("nest({rest}) names no router"));
    }
    Ok((prefix, group))
}

/// Parse one `.route("path", get(handler))` tail into the path and its
/// method/handler pairs.
fn route_line(rest: &str) -> Result<(String, Vec<(Method, String)>), String> {
    let quoted = rest
        .strip_prefix('"')
        .ok_or_else(|| format!("expected a quoted route in .route({rest})"))?;
    let end = quoted
        .find('"')
        .ok_or_else(|| format!("unterminated route in .route({rest})"))?;
    let path = quoted.get(..end).unwrap_or("").to_string();
    let expr = quoted.get(end + 1..).unwrap_or("");
    let mut methods: Vec<(Method, String)> = Vec::new();
    for (index, _) in expr.match_indices('(') {
        let before = expr.get(..index).unwrap_or("");
        let token: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect::<Vec<char>>()
            .into_iter()
            .rev()
            .collect();
        let Some(method) = method_token(&token) else {
            continue;
        };
        let after = expr.get(index + 1..).unwrap_or("");
        let handler: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':'))
            .collect();
        if !handler.is_empty() {
            methods.push((method, handler));
        }
    }
    if methods.is_empty() {
        return Err(format!("no method/handler pair in .route(\"{path}\", ...)"));
    }
    Ok((path, methods))
}

/// Map a handler-combinator token to a [`Method`].
fn method_token(token: &str) -> Option<Method> {
    match token {
        "get" => Some(Method::Get),
        "post" => Some(Method::Post),
        "put" => Some(Method::Put),
        "patch" => Some(Method::Patch),
        "delete" => Some(Method::Delete),
        "head" => Some(Method::Head),
        "options" => Some(Method::Options),
        "trace" => Some(Method::Trace),
        "connect" => Some(Method::Connect),
        _ => None,
    }
}

/// Apply the composition to the declared groups, yielding every served
/// route with its effective authentication.
fn served_routes(groups: &[Group], composition: &Composition) -> Result<Vec<RouteDecl>, String> {
    let mut used: Vec<&str> = Vec::new();
    let mut overrides_seen: Vec<bool> = vec![false; AUTH_OVERRIDES.len()];
    let mut routes: Vec<RouteDecl> = Vec::new();
    for (prefix, name) in composition {
        if used.contains(&name.as_str()) {
            return Err(format!("router `{name}` is mounted more than once"));
        }
        used.push(name);
        let group = groups
            .iter()
            .find(|group| &group.name == name)
            .ok_or_else(|| format!("mounted router `{name}` is not declared"))?;
        let mount = prefix.clone().unwrap_or_default();
        for (path, methods) in &group.routes {
            let route = format!("{mount}{path}");
            for (method, handler) in methods {
                let override_auth = if group.bearer {
                    None
                } else {
                    auth_override(method, &route)
                };
                let (auth, auth_note) = match override_auth {
                    Some((auth, note)) => {
                        let position = AUTH_OVERRIDES
                            .iter()
                            .position(|(m, r, _, _)| *m == method.as_str() && *r == route)
                            .ok_or_else(|| format!("override lookup lost {route}"))?;
                        if let Some(flag) = overrides_seen.get_mut(position) {
                            *flag = true;
                        }
                        (auth, Some(note))
                    }
                    None => (
                        if group.bearer {
                            AuthKind::Required
                        } else {
                            AuthKind::None
                        },
                        None,
                    ),
                };
                routes.push(RouteDecl {
                    group: group.name.clone(),
                    route: route.clone(),
                    method: method.clone(),
                    handler: handler.clone(),
                    auth,
                    auth_note,
                });
            }
        }
    }
    for group in groups {
        if !used.contains(&group.name.as_str()) {
            return Err(format!(
                "router `{}` is declared but never mounted",
                group.name
            ));
        }
    }
    if let Some(position) = overrides_seen.iter().position(|seen| !seen) {
        let (method, route, _, _) = AUTH_OVERRIDES
            .get(position)
            .ok_or_else(|| String::from("override index lost"))?;
        return Err(format!(
            "stale auth override for {method} {route}: no such served route"
        ));
    }
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for decl in &routes {
        if !seen.insert((decl.route.as_str(), decl.method.as_str())) {
            return Err(format!(
                "duplicate route declaration: {} {}",
                decl.method, decl.route
            ));
        }
    }
    Ok(routes)
}

/// Look up an in-handler auth override.
fn auth_override(method: &Method, route: &str) -> Option<(AuthKind, &'static str)> {
    AUTH_OVERRIDES
        .iter()
        .find(|(m, r, _, _)| *m == method.as_str() && *r == route)
        .map(|(_, _, auth, note)| (*auth, *note))
}

/// Build the entry-point inventory from the extracted routes.
fn build_inventory(routes: &[RouteDecl]) -> Inventory {
    let mut inventory = Inventory::new();
    for decl in routes {
        inventory.add(EntryPoint::new(
            &decl.handler,
            &decl.route,
            std::slice::from_ref(&decl.method),
            decl.auth,
            SourceKind::Static,
        ));
    }
    inventory
}

/// The modeled deployment graph: internet -> router -> handlers ->
/// services -> data stores, with every edge's meaning declared here.
fn attack_model() -> Result<AttackModel, String> {
    let mut nodes: Vec<(&'static str, NodeKind)> = Vec::new();
    let internet = node(&mut nodes, "internet", NodeKind::EntryPoint);
    let router = node(&mut nodes, "edge_router", NodeKind::Service);
    let open = node(&mut nodes, "open_handlers", NodeKind::Service);
    let passkey = node(&mut nodes, "passkey_handlers", NodeKind::Service);
    let bearer = node(&mut nodes, "bearer_handlers", NodeKind::Service);
    let tenant = node(&mut nodes, "tenant_service", NodeKind::Service);
    let backup = node(&mut nodes, "backup_service", NodeKind::Service);
    let usage = node(&mut nodes, "usage_service", NodeKind::Service);
    let ledger = node(&mut nodes, "ledger_service", NodeKind::Service);
    let jobs = node(&mut nodes, "jobs_service", NodeKind::Service);
    let passkey_store = node(&mut nodes, "passkey_store", NodeKind::Credential);
    let api_token = node(&mut nodes, "api_token", NodeKind::Credential);
    let oidc_issuer = node(&mut nodes, "oidc_issuer", NodeKind::Credential);
    let tenant_root = node(&mut nodes, "tenant_root", NodeKind::DataStore);
    let job_store = node(&mut nodes, "job_store", NodeKind::DataStore);
    let ledger_db = node(&mut nodes, "ledger_db", NodeKind::DataStore);
    let metrics_registry = node(&mut nodes, "metrics_registry", NodeKind::DataStore);
    let backup_script = node(&mut nodes, "backup_script", NodeKind::Asset);
    debug_assert_eq!(internet, INTERNET);
    debug_assert_eq!(passkey_store, 10);
    debug_assert_eq!(backup_script, 17);

    let mut edges: Vec<Edge> = Vec::new();
    let mut edge = |from: usize, to: usize, kind: EdgeKind, weight: u32, why: &'static str| {
        edges.push(Edge {
            from,
            to,
            kind,
            weight,
            why,
        });
    };
    edge(
        internet,
        router,
        EdgeKind::Exposure,
        1,
        "TCP to the loopback listener through the edge proxy",
    );
    edge(
        router,
        open,
        EdgeKind::Exposure,
        1,
        "open routes dispatch with no auth layer",
    );
    edge(
        router,
        passkey,
        EdgeKind::Exposure,
        2,
        "no bearer layer; ceremony checks inside the handlers",
    );
    edge(
        router,
        bearer,
        EdgeKind::Exposure,
        4,
        "require_bearer: static token or OIDC Admin JWT",
    );
    edge(
        open,
        metrics_registry,
        EdgeKind::Dependency,
        1,
        "metrics handler renders the registry",
    );
    edge(
        passkey,
        passkey_store,
        EdgeKind::Trust,
        1,
        "credential and session reads/writes",
    );
    edge(
        bearer,
        api_token,
        EdgeKind::Trust,
        1,
        "static bearer compare (constant-time)",
    );
    edge(
        bearer,
        oidc_issuer,
        EdgeKind::Trust,
        2,
        "JWKS validation plus Admin realm-role check",
    );
    edge(
        bearer,
        tenant,
        EdgeKind::Trust,
        1,
        "tenant list/get handlers",
    );
    edge(bearer, backup, EdgeKind::Trust, 1, "trigger_backup handler");
    edge(
        bearer,
        usage,
        EdgeKind::Trust,
        1,
        "usage summary and per-tenant handlers",
    );
    edge(bearer, ledger, EdgeKind::Trust, 2, "durable statement read");
    edge(bearer, jobs, EdgeKind::Trust, 1, "job list/get handlers");
    edge(
        tenant,
        tenant_root,
        EdgeKind::Dependency,
        1,
        ".credentials and compose-status reads",
    );
    edge(
        usage,
        tenant_root,
        EdgeKind::Dependency,
        1,
        "tenant enumeration for metering",
    );
    edge(
        usage,
        metrics_registry,
        EdgeKind::Dependency,
        1,
        "metering gauges",
    );
    edge(
        ledger,
        ledger_db,
        EdgeKind::Dependency,
        1,
        "SQLite journal (in-memory when HOSTING_LEDGER_DB is unset)",
    );
    edge(jobs, job_store, EdgeKind::Dependency, 1, "job history");
    edge(backup, job_store, EdgeKind::Dependency, 1, "job records");
    edge(
        backup,
        backup_script,
        EdgeKind::Escalation,
        1,
        "spawns tenant-backup.sh as a child process",
    );
    edge(
        backup_script,
        tenant_root,
        EdgeKind::Dependency,
        2,
        "reads tenant data to snapshot it",
    );

    let kinds: Vec<NodeKind> = nodes.iter().map(|(_, kind)| *kind).collect();
    let typed: Vec<TypedEdge> = edges
        .iter()
        .map(|edge| TypedEdge::new(edge.from, edge.to, edge.kind, edge.weight))
        .collect();
    let graph = TrustGraph::new(&kinds, &typed).map_err(|e| format!("attack graph: {e}"))?;
    Ok((nodes, edges, graph))
}

/// Append a node and return its id.
fn node(nodes: &mut Vec<(&'static str, NodeKind)>, name: &'static str, kind: NodeKind) -> usize {
    nodes.push((name, kind));
    nodes.len() - 1
}

/// One declared edge of the modeled graph.
struct Edge {
    from: usize,
    to: usize,
    kind: EdgeKind,
    weight: u32,
    why: &'static str,
}

/// A node name, or `?` for an id outside the model.
fn node_name(nodes: &[(&'static str, NodeKind)], id: usize) -> &'static str {
    nodes.get(id).map_or("?", |(name, _)| *name)
}

/// Display of an auth declaration.
fn auth_str(auth: AuthKind) -> &'static str {
    match auth {
        AuthKind::Required => "required",
        AuthKind::None => "none",
        AuthKind::Optional => "optional",
        AuthKind::Unknown => "unknown",
    }
}

/// Display of a node kind.
fn node_kind(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::EntryPoint => "EntryPoint",
        NodeKind::Service => "Service",
        NodeKind::Credential => "Credential",
        NodeKind::DataStore => "DataStore",
        NodeKind::Asset => "Asset",
    }
}

/// Display of an edge kind.
fn edge_kind(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Trust => "Trust",
        EdgeKind::Dependency => "Dependency",
        EdgeKind::Escalation => "Escalation",
        EdgeKind::Network => "Network",
        EdgeKind::Exposure => "Exposure",
    }
}

/// A fraction with two decimals, or `n/a` when undefined.
fn fraction(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}"),
        None => String::from("n/a"),
    }
}

/// Write the rendered report to `docs/SECURITY-SURFACE.md`.
///
/// # Errors
/// Returns a message when the directory cannot be created or the file
/// cannot be written.
pub fn write_artifact(report: &str) -> Result<(), String> {
    let path = artifact_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::write(&path, report).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Entry point: print the report, or write it with `--write`.
pub fn main() {
    let write = std::env::args().any(|arg| arg == "--write");
    match render() {
        Ok(report) => {
            if write {
                if let Err(error) = write_artifact(&report) {
                    eprintln!("security_surface: {error}");
                    std::process::exit(1);
                }
                println!("security_surface: wrote docs/SECURITY-SURFACE.md");
            } else {
                print!("{report}");
            }
        }
        Err(error) => {
            eprintln!("security_surface: {error}");
            std::process::exit(1);
        }
    }
}
