# Moving from New API

[New API](https://github.com/QuantumNous/new-api) and Floway store different
things, so this is a conversion: a script reads the database of New API and
writes a backup file, which the dashboard of a new Floway server imports.
New API itself is only read, and can go on running until you switch.

This way was tried with New API 1.0.0-rc.53 on SQLite, PostgreSQL 15 and later,
and MySQL 8.4, and with Floway 0.1.0.

## What comes along

| New API | Floway |
|---|---|
| Accounts | Accounts with their old password. Two-factor codes, recovery codes, and sign-ins with GitHub and LINUX DO keep working (the latter two need their [environment variables](../docker/docker-compose.yml)). |
| The root account | The administrator that Floway has already. Its password stays the one of Floway; its tokens come along. |
| Tokens | API keys with the same `sk-…`, so clients only change the address. |
| Channels | One upstream for each key of a channel, tried in the order of their priority, with the models and the model mapping of the channel. |
| Groups | Groups whose members may use the upstreams of the channels that were for the group. |

## What does not

**Floway has no balances and no prices for users.** There is no quota, top-up,
redemption code or subscription: who may use an upstream may use it without
limit. If you sell access, stay with New API.

- **Limits of a token** (quota, models, IP addresses, a future expiry) have no
  counterpart. Such keys are imported *disabled*, as are those of accounts
  whose balance is used up, so that nobody gets more than before unnoticed.
  `--enable-restricted` leaves them enabled.
- **Administrators** become ordinary accounts, since an administrator of Floway
  sees every credential. Promote them by hand.
- **Channels** of the types Azure, AWS, Vertex AI, Ollama, Codex, Cohere,
  MiniMax and a few more are listed for you to add by hand: Floway has kinds of
  its own for most of these. Weights and overrides of parameters and headers
  are left out.
- **Models** for speech, video, music and reranking are left out.
- **Logs and statistics** stay in New API, and passkeys have to be registered
  again.

## 1. Start Floway

Start a new server next to New API, on another port. The import wants one that
nobody has set up yet.

```bash
docker run -d --name floway -p 8788:8788 -v floway-data:/data \
  -e ADMIN_KEY='replace-with-a-secret' ghcr.io/liuran001/floway-rs:0.1.1
```

Open <http://localhost:8788>, leave the username blank and sign in with
`ADMIN_KEY`. Under **Backup & restore**, export a backup. The next steps call it
`floway-backup.json`.

## 2. Get the data of New API

**SQLite** (no `SQL_DSN` is set): stop New API for a moment and copy
`one-api.db` from its data directory, so that the copy is complete.

```bash
docker stop new-api && cp ./data/one-api.db . && docker start new-api
```

**PostgreSQL**, which the compose file of New API uses, with its container,
user and database as they are called there:

```bash
mkdir new-api-data
for table in channels tokens users two_fas two_fa_backup_codes; do
  docker exec postgres psql -U root -d new-api -At \
    -c "SELECT row_to_json(t) FROM $table t" > new-api-data/$table.jsonl
done
```

**MySQL**, likewise:

```bash
mkdir new-api-data
query() { docker exec -e MYSQL_PWD='the-password' mysql mysql -uroot -N -r new-api -e "$1"; }
for table in channels tokens users two_fas two_fa_backup_codes; do
  columns=$(query "SET group_concat_max_len = 100000; SELECT GROUP_CONCAT(QUOTE(column_name), ', \`', column_name, '\`') FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = '$table'")
  query "SELECT JSON_OBJECT($columns) FROM $table" > new-api-data/$table.jsonl
done
```

An old version of New API may not have the two `two_fa` tables. Delete their
empty files then.

## 3. Convert

With Node.js 24 or newer, and the script of this repository, which needs nothing
else:

```bash
curl -O https://raw.githubusercontent.com/liuran001/floway-rs/main/scripts/from-new-api.mjs
node from-new-api.mjs one-api.db floway-backup.json converted.json
```

For PostgreSQL and MySQL, name the directory `new-api-data` instead of
`one-api.db`.

It prints what it left out or changed. **Read that list**: accounts that got
another name (Floway takes letters, digits and `_ . -` only), keys that are
disabled, and channels to add by hand.

The files hold every password hash, API key and upstream credential. Delete them
when you are done.

## 4. Import

Under **Backup & restore**, choose `converted.json`, leave **Replace existing
data** unchecked, and import. Importing the file again overwrites the same
accounts, keys and upstreams rather than adding them twice.

Then:

1. Add the channels that were listed, and give the groups access to them under
   **Permissions**.
2. Open an upstream of each kind and try a model. The script goes by the names
   of the models to tell chat, embeddings and images apart; correct what it got
   wrong.
3. Sign in as one of the accounts, and send a request with an old key:

   ```bash
   curl http://localhost:8788/v1/chat/completions -H 'Authorization: Bearer sk-…' \
     -H 'Content-Type: application/json' \
     -d '{"model": "…", "messages": [{"role": "user", "content": "Hello"}]}'
   ```

## 5. Switch

Point your domain or reverse proxy at Floway, and stop New API. Accounts and
tokens made in New API after step 2 are not in Floway: close registration before
that, or convert and import once more right before you switch.

To go back, point the domain at New API again. Nothing was changed there.

## Tokens of another group

A token of New API may belong to another group than its owner. Its owner then
becomes a member of both groups in Floway, and the key is limited to the
upstreams of its own. Floway follows that limit only while the owner may see the
upstreams (`Upstream.View`); without it, the key reaches everything that its
owner may use. The script lists these keys.
