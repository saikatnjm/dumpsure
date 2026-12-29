# Dumpsure

<p align="center">
  <a href="https://rustyard.store/apps/dumpsure/"><img src="https://rustyard.store/badge.svg" alt="Listed on Rustyard" height="56"></a>
</p>

Backups of databases, Docker volumes and folders that are proven to restore. **[Try the live demo](https://saikatnjm.github.io/dumpsure/)**

Dumpsure backs up PostgreSQL, MySQL, MariaDB, MongoDB and Redis in Docker, and also Docker volumes and folders. Then it restores the newest backup into a separate temporary place and compares every table and row count, or every file: every week by itself, or whenever you press **Test now**. You see one plain answer: your backups restore, or what is wrong and what to do.

One small program written in Rust, about 2.6 MB. No separate database or runtime to look after.

![The overview page: everything is proven to restore](docs/overview.png)

This is an early version. Try it on data you can lose before you rely on it. Buckets and email alerts are tested only against stand-ins on one computer so far, not yet with a real S3 provider or a mail server that needs a password.

**Guides:** [test a Postgres backup](https://saikatnjm.github.io/dumpsure/blog/test-a-postgres-backup.html), [all backup guides](https://saikatnjm.github.io/dumpsure/blog/), and [how Dumpsure compares](https://saikatnjm.github.io/dumpsure/compare.html) with other tools.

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

Once a day, Dumpsure asks GitHub for the newest version number and tells you on its page when there is a newer one. It never updates by itself, and it sends nothing about you or your data. You can turn this off in Settings.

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

2. In Dumpsure, press **Add a backup**, pick `sample`, then `shop`, then **Save and back up**.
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

A computer that is switched off cannot send alerts. For that, add an **Outside monitor** address on the Alerts page, for example from healthchecks.io. Dumpsure calls it after each backup while everything has a recent good one, and the monitor warns you when the calls stop.

## Restore without Dumpsure

A backup is a normal `pg_dump` file, a zipped `mysqldump` file for MySQL and MariaDB, a zipped `mongodump` archive for MongoDB, a zipped snapshot (`.rdb`) for Redis, or a `.tar.gz` for files. The page of each one shows these steps with your own names filled in.

```sh
sha256sum -c shop_2026-12-28_0200.dump.sha256
docker run -d --name restored -e POSTGRES_PASSWORD=change-me postgres:17
sleep 10
docker exec -i restored pg_restore -U postgres -C -d postgres --no-owner --no-privileges < shop_2026-12-28_0200.dump
```

For MySQL (for MariaDB, write `mariadb` in place of `mysql`):

```sh
docker run -d --name restored -e MYSQL_ROOT_PASSWORD=change-me mysql:8.4
sleep 30
gunzip < blog_2026-12-28_0200.sql.gz | docker exec -i restored mysql -uroot -pchange-me
```

For MongoDB:

```sh
docker run -d --name restored mongo:8.0
sleep 10
gunzip < shop_2026-12-28_0200.archive.gz | docker exec -i restored mongorestore --archive
```

For Redis, which reads the backup when it starts:

```sh
docker run --rm -i -v restored:/data redis:7 sh -c 'gunzip > /data/dump.rdb' < all_keys_2026-12-28_0200.rdb.gz
docker run -d --name restored -v restored:/data redis:7
```

For a folder, or a Docker volume:

```sh
mkdir restored && sudo tar xpzf website_2026-12-28_0200.tar.gz -C restored

docker volume create restored
docker run --rm -i -v restored:/data alpine tar xz -C /data < shop-uploads_2026-12-28_0200.tar.gz
```

Restore a database into an empty server: the backup replaces tables that have the same names. Use the same database version as before, or a newer one.

## Under the hood

- **One Rust program** with its own small web server. The page is plain JavaScript, built into the program.
- **SQLite**, also built in, keeps the history and settings in one file.
- **Your database's own tools** make the backups: `pg_dump`, `mysqldump`, `mongodump` or `redis-cli --rdb`, run inside your container, so versions always match. S3 buckets go through `rclone`.
- **Same-moment counts.** PostgreSQL's row counts come from the same snapshot as the backup. MySQL and MariaDB cannot share a snapshot between programs, so Dumpsure counts the rows inside the backup while it is written, then checks them against the live database. A Redis snapshot is one single moment, and its keys are counted in the saved file. For MongoDB, the counts are those of the copy itself, checked against the live database.

- **Files** go through Dumpsure itself. It reads a volume from inside a container made from an empty image: read-only, with no network, nothing downloaded. A SQLite database among the files is copied through SQLite, so it is whole even while your app writes to it. The test unpacks everything into a temporary volume and compares each file's contents, owner, permissions and time, and has SQLite check its databases.

It uses 4.9 MB of memory while it waits and starts in under 0.1 seconds (about 0.3 the very first time). With about 1 GB of data, as 5 million rows or documents, 3 million Redis keys, or 5,000 files, on a 2019 laptop (Ryzen 5 3500U):

| What | Back up | Restore and compare |
|---|---|---|
| PostgreSQL 15 | 32 seconds | 55 seconds |
| MySQL 8.4 | 41 seconds | 2 min 41 s |
| MariaDB 11.8 | 39 seconds | 4 min 35 s |
| MongoDB 8.0 | 1 min 6 s | 4 min 32 s |
| Redis 7.4 | 34 seconds | 17 seconds |
| Docker volume | 23 seconds | 14 seconds |

Restore tests may use only one processor core and 1 GB of memory, so that your own apps keep running well.

## Good to know

- **Database users are not in a backup.** Create them, and their passwords, again after a restore.
- **Backups are not encrypted.** Use an encrypted disk, or your bucket's own encryption.
- **MySQL and MariaDB:** leave the user name empty to use root with the password the container was set up with. Other users may not see everything, and Dumpsure warns you or stops when that happens. MyISAM tables cannot be copied at one single moment, so InnoDB is safer.
- **MongoDB** is copied one collection at a time, so collections can be moments apart while your app writes. It needs the official image of version 5 or newer; 7.0 and 8.0 are tested. Sharded clusters are not supported. Leave the user name empty to use the root user the container was set up with; any other user needs the `backup` role to read everything.
- **Redis** 7 and 8 and Valkey 8 are tested. It is always backed up as a whole. Enter its password if it has one. Redis makes the snapshot in a second process, which needs some extra memory for a moment. A test loads everything into memory, so it needs about one and a half times the memory your data uses. Of a cluster, only the part in that container is saved.
- **A volume that holds a running database is refused.** Copying those files while they change gives a broken backup. Add the database instead. When a folder turns out to hold the data of PostgreSQL, MySQL, MariaDB or MongoDB, Dumpsure warns you. For any other database server, stop it before you copy its files.
- **Files that change while they are copied** are read again. If one never holds still, Dumpsure keeps the backup and warns you. Extended attributes and ACLs are not kept, and hard links become separate files.
- **Your data is only read.** Tests run in a temporary container with no network and limited memory, which is removed afterwards.
- **Access to Docker is access to the whole computer.** Dumpsure needs it, so the service runs as root. Keep the page on `127.0.0.1`, or put HTTPS in front of it.
- **The test uses the database image already on this computer** and never downloads one. Extensions that must load when PostgreSQL starts, such as TimescaleDB, are not supported yet.
- **Passwords** are kept in `secrets.json` in the data folder, readable only by the user that runs Dumpsure.

## Commands

```
dumpsure serve                                    the web page and the schedule
dumpsure backup <container> <database> --to <folder>
dumpsure test <container> <database>
dumpsure backup volume <name> --to <folder>
dumpsure backup folder <path> --to <folder>
dumpsure list
dumpsure reset-password                           if you forgot it
```

With the service installed, add `sudo` and `--data /var/lib/dumpsure`.

## Develop

```sh
cargo test                       # quick
cargo test -- --include-ignored  # needs Docker with postgres:15, mysql:8.4, mariadb:11.8, mongo:8.0 and redis:7, and rclone
```

Licence: Apache-2.0
