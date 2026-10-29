# paperless-ngx on an Orbit node

```sh
mkdir -p ~/.orbit-data/paperless/{data,media,consume,export}
export PAPERLESS_ADMIN_PASSWORD='choose-one' PAPERLESS_SECRET_KEY="$(openssl rand -hex 32)"
docker compose -p paperless -f deploy/paperless/docker-compose.yml up -d
```

Set `PAPERLESS_ROOT` to keep the data elsewhere (default `~/.orbit-data/paperless`).

Register the service and its adapter with Orbit (from any node; `--node` is the
node that runs it):

```sh
orbit service add paperless --node vps \
  --compose "$PWD/deploy/paperless/docker-compose.yml" --project paperless --main webserver \
  --web-ui 'http://{host}:8000'

# API token: paperless web UI → profile → "Auth token", then on the vps node:
orbit secret set paperless_token <token>
orbit adapter add paperless --kind paperless --service paperless \
  --setting base_url=http://127.0.0.1:8000 --setting token_secret=paperless_token

orbit services
orbit logs paperless -f
```

`orbit stop paperless` records `desired = stopped`, so the node's reconcile loop
keeps it stopped; `orbit start paperless` flips it back.
