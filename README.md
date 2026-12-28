# Dumpsure

PostgreSQL backups that are proven to restore. **[Try the live demo](https://saikatnjm.github.io/dumpsure/)**

Dumpsure backs up databases that run in Docker, then restores the newest backup into a separate temporary database and compares every table and row count: every week by itself, or whenever you press **Test now**. You see one plain answer: your backups restore, or what is wrong and what to do.

One small program written in Rust, about 2 MB. No separate database or runtime to look after.

![The overview page: every database is proven to restore](docs/overview.png)

This is a first version (0.1.0). Try it on data you can lose before you rely on it.

## Install

You need Linux with systemd, Docker and `curl`. For S3 buckets you also need [rclone](https://rclone.org/install/).

```sh
curl -fsSL https://saikatnjm.github.io/dumpsure/install.sh | sh
```

This downloads the newest version for x86_64 or ARM, checks it, and asks for your password to install the service. Run it again to update. To remove Dumpsure and keep your backups:

```sh
curl -fsSL https://saikatnjm.github.io/dumpsure/install.sh | sh -s -- --remove
```

The installer prints a setup code. Open <http://127.0.0.1:7432>, enter the code and choose a password.

To only try it, download the `.tar.gz` for your computer from [Releases](https://github.com/saikatnjm/dumpsure/releases/latest), unpack it, and run `./dumpsure serve` in the new folder.

To build it yourself with [Rust](https://rustup.rs):

```sh
git clone https://github.com/saikatnjm/dumpsure.git
cd dumpsure
cargo build --release
cp target/release/dumpsure packaging/
sudo sh packaging/install.sh
```

On a server, reach the page through SSH, then open the same address on your own computer:

```sh
ssh -L 7432:127.0.0.1:7432 you@your-server
```

## Try it in 10 minutes

This uses a throwaway database, so nothing real is touched.

1. Start a sample database:

   ```sh
   docker run -d --name sample -e POSTGRES_PASSWORD=sample postgres:17
   sleep 10
   docker exec sample psql -U postgres -c "create database shop"
   docker exec sample psql -U postgres -d shop -c "create table orders as select id, now() as made from generate_series(1, 5000) id"
   ```

2. In Dumpsure, press **Add a database**, pick `sample`, then `shop`, then **Save and back up**.
3. Press **Test now**. After a few seconds it says **Your backups restore**.
4. Set up an alert. This small receiver prints whatever it gets. Leave it running in its own terminal:

   ```sh
   python3 -c '
   import http.server as h
   class R(h.BaseHTTPRequestHandler):
       def do_POST(s):
           print(s.rfile.read(int(s.headers["Content-Length"])).decode(), flush=True)
           s.send_response(200); s.end_headers()
   h.HTTPServer(("127.0.0.1", 9000), R).serve_forever()'
   ```

   On the **Alerts** page, enter `http://127.0.0.1:9000` as the webhook and press **Save and send a test**.
5. Break the newest backup on purpose. If you did not install the service, use `~/dumpsure-backups` in place of `/var/backups/dumpsure`:

   ```sh
   file=$(sudo sh -c 'ls -t /var/backups/dumpsure/sample/*.dump | head -1')
   printf broken | sudo dd of="$file" bs=1 seek=2000 conv=notrunc
   ```

6. Press **Test now** again. The page says the checksum is wrong, and the alert arrives.

Clean up with `docker rm -fv sample`.

## What it does

- **Backs up** every day at 02:00 and **tests** every Sunday at 03:00. Change both on the Schedule page.
- **Keeps** 7 daily, 4 weekly and 6 monthly backups, and everything from the last 24 hours. It removes nothing until a restore test has passed, and never removes the last backup that passed one.
- **Alerts** by email or webhook when a backup or test fails, or when a planned one was missed.
- **Stores** backups in a folder or an S3-compatible bucket. For a bucket, the test fetches the stored file, so it proves what is really there.

A computer that is switched off cannot send alerts. For that, add an **Outside monitor** address on the Alerts page, for example from healthchecks.io. Dumpsure calls it after each backup while every database has a recent good one, and the monitor warns you when the calls stop.

## Restore without Dumpsure

A backup is a normal `pg_dump` file. Each database's page shows these steps with your own names filled in.

```sh
sha256sum -c shop_2026-12-28_0200.dump.sha256
docker run -d --name restored -e POSTGRES_PASSWORD=change-me postgres:17
sleep 10
docker exec -i restored pg_restore -U postgres -C -d postgres --no-owner --no-privileges < shop_2026-12-28_0200.dump
```

Use the same PostgreSQL version as before, or a newer one.

## Good to know

- **Database users are not in a backup.** Create them, and their passwords, again after a restore.
- **Backups are not encrypted.** Use an encrypted disk, or your bucket's own encryption.
- **Your database is only read.** Tests run in a temporary container with no network and limited memory, which is removed afterwards.
- **Access to Docker is access to the whole computer.** Dumpsure needs it, so the service runs as root. Keep the page on `127.0.0.1`, or put HTTPS in front of it.
- **The test uses the database image already on this computer** and never downloads one. Extensions that must load when PostgreSQL starts, such as TimescaleDB, are not supported yet.
- **Passwords** are kept in `secrets.json` in the data folder, readable only by the user that runs Dumpsure.

## Commands

```
dumpsure serve                                    the web page and the schedule
dumpsure backup <container> <database> --to <folder>
dumpsure test <container> <database>
dumpsure list
dumpsure reset-password                           if you forgot it
```

With the service installed, add `sudo` and `--data /var/lib/dumpsure`.

## Develop

```sh
cargo test                       # quick
cargo test -- --include-ignored  # needs Docker with postgres:15, and rclone
```

Licence: Apache-2.0
