# RustXNG deployment kit

Production deployment options for a self-hosted RustXNG instance. Each runs
RustXNG as a non-root user and exposes `/healthz` and `/readyz` for probes.

| Option | Files | Best for |
| --- | --- | --- |
| Docker Compose | [docker-compose.yml](docker-compose.yml) | single host, quickest start |
| Docker / Podman | `docker run` below | single container without Compose |
| systemd | [systemd/rustxng.service](systemd/rustxng.service) | bare-metal or VM, no container runtime |
| Kubernetes | [kubernetes/](kubernetes/deployment.yaml) | multi-replica clusters |
| Reverse proxy | [proxy/nginx.conf](proxy/nginx.conf), [proxy/Caddyfile](proxy/Caddyfile) | public HTTPS endpoint |

## Docker Compose

Copy the settings with `search.local_index_path` set to the mounted volume.
Set `secret_key` and review the enabled engines before starting Compose.

```bash
sed 's|^local_index_path = .*|local_index_path = "/var/lib/rustxng/index-docs"|' \
  settings.toml > deploy/settings.toml
install -d -o 10001 -g 10001 deploy/data      # writable index volume (uid of the image user)
docker compose -f deploy/docker-compose.yml up -d
docker compose -f deploy/docker-compose.yml ps   # "healthy" once /healthz answers
```

Compose binds RustXNG to `0.0.0.0` inside the container and publishes the port
on host loopback at `127.0.0.1:29483:29483`. It mounts the settings
read-only, keeps the index in `./data`, sets `no-new-privileges:true`, drops
all capabilities, runs the container read-only (tmpfs `/tmp`), and limits
resources to 512 MiB / 2 CPUs. The healthcheck runs
[healthcheck.sh](healthcheck.sh), which probes `/healthz` (must be 200) and
`/readyz` (200 or 503).

## Docker / Podman single container

In `settings.toml`, set `local_index_path = "/var/lib/rustxng/index-docs"`
under `[search]` to use the mounted data directory.

```bash
install -d -o 10001 -g 10001 ./rustxng-data
docker run -d --name rustxng \
  --user 10001:10001 \
  --security-opt no-new-privileges:true \
  --cap-drop ALL --read-only --tmpfs /tmp \
  -p 127.0.0.1:29483:29483 \
  -v "$PWD/settings.toml:/app/settings.toml:ro" \
  -v "$PWD/rustxng-data:/var/lib/rustxng" \
  -e SEARXNG_SETTINGS_PATH=/app/settings.toml \
  --memory 512m --cpus 2 \
  ghcr.io/rustxng/rustxng:latest --bind 0.0.0.0 --port 29483
```

## systemd

```bash
sudo install -m 0644 deploy/systemd/rustxng.service /etc/systemd/system/
sudo install -d -m 0750 /etc/rustxng
sudo install -m 0640 settings.toml /etc/rustxng/settings.toml
sudo systemctl daemon-reload && sudo systemctl enable --now rustxng
```

systemd loads the root-owned settings file with `LoadCredential=` and passes
the service a read-only copy at `%d/settings.toml`. The unit uses
`DynamicUser=yes`, `ProtectSystem=strict`, `ProtectHome=yes`,
`PrivateTmp=yes`, `NoNewPrivileges=yes`, and only `/var/lib/rustxng` is
writable (`ReadWritePaths`). It stops with `SIGTERM` and waits up to 15 s for
in-flight requests to drain, and caps memory at 512 MiB.

## Kubernetes

Set `search.local_index_path` to the mounted PVC when creating the ConfigMap.

```bash
sed 's|^local_index_path = .*|local_index_path = "/var/lib/rustxng/index-docs"|' \
  settings.toml | kubectl create configmap rustxng-config --from-file=settings.toml=/dev/stdin
# create a PVC named rustxng-index (writable by uid/gid 10001, see fsGroup in the Deployment)
kubectl apply -f deploy/kubernetes/deployment.yaml \
  -f deploy/kubernetes/service.yaml \
  -f deploy/kubernetes/pdb.yaml \
  -f deploy/kubernetes/networkpolicy.yaml
```

The manifests set `runAsNonRoot: true`, `readOnlyRootFilesystem: true`,
`allowPrivilegeEscalation: false`, `capabilities.drop: [ALL]`, liveness on
`/healthz`, readiness on `/readyz`, and request/limit resources
(250m/128Mi → 2 CPU/512Mi). The NetworkPolicy default-denies traffic except
ingress on 29483 from the ingress namespace, DNS, and outbound 80/443 to
public addresses (drop the last rule for local-index-only deployments).

## Reverse proxy (public access)

Never publish the port directly. Terminate TLS in front:

- [nginx](proxy/nginx.conf): `proxy_buffering off` for `/research` SSE
  streaming, forwarded `X-Real-IP` / `X-Forwarded-For` / `X-Forwarded-Proto`
  headers, and `limit_req` zones (10 r/s API, 5 r/s UI) as a first layer; the
  server-side `server.limiter` stays on as the second.
- [Caddy](proxy/Caddyfile): `reverse_proxy` with `flush_interval -1` so SSE
  frames stream unbuffered; rate-limit guidance in comments.

## Probes and monitoring

- `GET /healthz` → always `200 OK` while the process lives.
- `GET /readyz` → `200` when at least one engine or an open local index can
  serve searches; `503` otherwise (JSON body with reasons).
- `GET /metrics` → OpenMetrics text (disable with
  `general.enable_metrics = false`, which answers 404).

See [docs/OPERATIONS.md](../docs/OPERATIONS.md) for the full runbook:
backup/restore/verify, graceful shutdown, monitoring and disaster recovery.
