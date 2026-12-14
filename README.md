# Dapan 🎀

A cute Vietnamese Discord bot written in Rust.

- 🎶 **Music**: plays YouTube links, playlists or searches, and Spotify tracks, albums and playlists (it finds each Spotify song on YouTube).
- 💿 **Home music library** (owner only, hidden from non-admins): `/speaker play` plays lossless FLAC from the server's own library (~/projects/music) on the laptop's speaker jack, with `/speaker pause · resume · next · prev · stop · volume · now`; `/flac` plays a library song or album in voice chat. `/play` from the owner while nobody is in voice (you or Dapan) plays the library match on the home speaker instead. Needs `MUSIC_TOKEN`.
- 🟢 **Spotify on the home speaker** (owner only, hidden from non-admins): `/spotify play` plays a song (Spotify search) or an open.spotify.com song / album / playlist link on the server's Spotify Connect speaker "Marshall Stanmore IV" (Spotify Soloist, see the music repo's `spotify-connect/`), with `/spotify pause · resume · next · prev · volume · now`. It runs `soloist ctl` (`SOLOIST_BIN`, default ~/.local/soloist/soloist). Spotify and `/speaker` pause each other.
- 🗣️ **Text to speech**: reads Vietnamese in voice chat with a local AI voice on your GPU ([VieNeu-TTS](https://github.com/pnnbao97/VieNeu-TTS), free), or Microsoft's *HoaiMy* voice as a fallback. Long text is read sentence by sentence, and music volume drops while it talks.
- 📊 **Task tracking**: `/tasks` shows what Dapan is doing and how long each step took.
- ☀️ **Weather**: `/weather`, a morning forecast, and alerts for heavy rain, storms or heat (Open-Meteo, no key needed). Each server can also get a daily forecast: `/weather-daily set gio:07:00 thanh_pho:Đà Nẵng kenh:#general` (time is in that city's time zone; `show`, `test`, `off`; needs Manage Server).
- 📅 **Calendar**: reminds you before events in Google Calendar, plus your own `/remind` reminders.
- 📹 **Camera alerts**: a local push endpoint (`POST http://127.0.0.1:7690/push`, loopback only, `PUSH_LISTEN`) lets programs on the server post alerts. The Home Cameras page (~/apps/cctv) uses it for rules like *a person in the yard between 00:00 and 05:00*; the alert comes with a snapshot, in the rule's channel or Dapan's usual notifications.
- 🔁 **Repeating reminders**: `/routine add uống nước mỗi 30min` nags you on a schedule, and reads it aloud on the laptop's own speakers.
- 🔤 **Word chain**: `/word-chain` starts a game against Dapan in a thread. Vietnamese chains by syllable (*cá mập → mập mạp → mạp…*), English by last letter (*pebble → egg*). Each turn has 30 s (`thoi_gian` sets 5–600 s); run out and you lose. Words are checked against a Vietnamese/English dictionary that the bot downloads to `data/dict/` on its first start (see `src/dictionary.rs`); after that it works offline, and you can add words to those files.

## 1. Install the tools (Windows)

```powershell
winget install Rustlang.Rustup Kitware.CMake yt-dlp.yt-dlp Gyan.FFmpeg
winget install Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
# Recommended: yt-dlp uses Deno to read YouTube reliably
winget install DenoLand.Deno --source winget
```

Open a **new** terminal after installing so the PATH updates. Keep yt-dlp up to date, because YouTube changes often: `yt-dlp -U` (or `winget upgrade yt-dlp.yt-dlp`).

## 2. Create the Discord bot

1. Go to https://discord.com/developers/applications, click **New Application**, open **Bot**, and click **Reset Token**. Copy the token.
2. On the same page, turn on **Message Content Intent** (needed to read the TTS channel aloud).
3. Under **OAuth2 → URL Generator**, select the scopes `bot` and `applications.commands`. Then select the permissions *View Channels, Send Messages, Send Messages in Threads, Create Public Threads, Embed Links, Add Reactions, Connect, Speak*. Open the generated link and invite the bot to your server.
4. To get IDs: in Discord, go to Settings → Advanced and turn on Developer Mode. Then right-click a server, channel or user and choose **Copy ID**.

## 3. Configure

```powershell
copy .env.example .env
notepad .env
```

Only `DISCORD_TOKEN` is required. Set `GUILD_ID` so slash commands appear immediately.

- **Google Calendar**: open Google Calendar settings, choose your calendar, and copy **Secret address in iCal format** into `ICAL_URL`.
- **Spotify playlists**: create an app at https://developer.spotify.com/dashboard and copy its Client ID and Secret.

## 4. Run

```powershell
cargo run --release
```

## 5. Keep it running (starts with Windows, in the background)

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install-autostart.ps1
```

Windows asks for administrator permission (UAC); click **Yes**. The script creates two scheduled tasks, **Dapan Discord Bot** and **Dapan TTS Server** (the second only if the local voice is installed). They:
- **start when Windows boots**, even before you log in, and keep running after you log out.
- **run in the background** in a separate Windows session, so no console window ever appears. Windows runs them as your user without storing your password.

Each task runs a script (`scripts\run-dapan.ps1` or `scripts\run-tts-server.ps1`) that:
- restarts the program whenever it stops. After a quick crash it waits 10 s, then 20 s, and so on, up to 5 minutes; after a normal run it restarts in 5 s.
- writes everything to `logs\dapan-YYYY-MM-DD.log` and `logs\tts-YYYY-MM-DD.log`, and deletes logs older than 14 days.
- builds Dapan if the binary is missing, and waits for `.env` if it hasn't been created yet.
- runs only one copy at a time.

Day-to-day commands (each asks for administrator permission):

```powershell
Get-Content logs\dapan-$(Get-Date -f yyyy-MM-dd).log -Tail 30 -Wait          # watch the log (no admin needed)
powershell -ExecutionPolicy Bypass -File scripts\restart-dapan.ps1           # restart, e.g. after editing .env
powershell -ExecutionPolicy Bypass -File scripts\restart-dapan.ps1 -Build    # rebuild + restart after changing code
powershell -ExecutionPolicy Bypass -File scripts\stop-dapan.ps1              # stop until the next boot
powershell -ExecutionPolicy Bypass -File scripts\uninstall-autostart.ps1     # remove the tasks
```

Set Windows Sleep to **Never** (Settings → System → Power) so the bot stays online.

**`.env` format:** if a value contains spaces, put it in double quotes, for example `HOME_CITY="Hà Nội"`. Dapan refuses to start with a clear error message if a line can't be read. Otherwise every setting after a bad line would be silently ignored.

## 6. Local voice (VieNeu-TTS, optional but recommended)

Microsoft's free voice is slow for long text. It generates audio at about playback speed, and it sometimes throttles. VieNeu-TTS v3 Turbo is a free (Apache 2.0) Vietnamese model that runs on your NVIDIA GPU, so speech starts almost instantly. It needs an NVIDIA driver 570 or newer, and about 6 GB of disk space.

```powershell
winget install Python.Python.3.11
cd tts-server
py -3.11 -m venv .venv
.venv\Scripts\python -m pip install torch==2.8.0 torchaudio==2.8.0 --index-url https://download.pytorch.org/whl/cu128
.venv\Scripts\python -m pip install "transformers==4.57.6" vieneu
.venv\Scripts\python samples.py      # optional: a sample of every voice in tts-server\samples
```

Then add these to `.env` and run `scripts\install-autostart.ps1` again, which also adds the **Dapan TTS Server** background task:

```
TTS_LOCAL_URL=http://127.0.0.1:5005
TTS_LOCAL_VOICE="Trúc Ly"
TTS_PITCH=0
```

- **Voices:** VieNeu has 25 preset voices (North, Central and South), for example *Trúc Ly* (default), *Mai Anh*, *Ngọc Huyền* and *Thùy Dung*. Listen to the files in `tts-server\samples` and put your favorite in `TTS_LOCAL_VOICE`. `TTS_PITCH` and `TTS_SPEED` still work on top if you want it cuter.
- **Your own voice:** put a clean 3–8 second clip at `tts-server\voices\<name>.wav`, restart the TTS server, and set `TTS_LOCAL_VOICE=<name>`. Only clone voices you have permission to use.
- **Fallback:** if the server is down or fails, Dapan uses Microsoft's voice automatically. `/tasks` shows which engine spoke ("local" or "Edge").
- **Logs:** the TTS server logs to `logs\tts-YYYY-MM-DD.log`.

## 7. Invite Dapan to other servers (friends)

1. In `.env`, leave `GUILD_ID=` empty. Dapan then registers its commands for every server and removes the old copies from your server, so nothing shows twice. Set `OWNER_USER_ID` to your own user ID. Restart Dapan.
2. In the Developer Portal, open your app, go to **Bot**, and turn on **Public Bot**.
3. Share this link. Replace `<CLIENT_ID>` with your Application ID from the Developer Portal's **General Information** page:
   `https://discord.com/oauth2/authorize?client_id=<CLIENT_ID>&scope=bot+applications.commands&permissions=3230784`

The person adding it needs **Manage Server** permission. New commands can take a few minutes to appear; Ctrl+R in Discord reloads them.

What's shared and what's private:
- Music, TTS, `/weather`, `/remind` and `/routine` work for everyone. Their replies (set, list, delete, pause) are private: only the person who ran the command sees them.
- Reading reminders aloud on the server's speakers (`doc_to`) is for the bot owner (`OWNER_USER_ID`) only; anyone else who sets it gets an error, and with no owner set nobody can.
- `/calendar` shows your Google Calendar only to you (`OWNER_USER_ID`). Everyone else sees only their own reminders, and the reply is private.
- The morning brief and weather/calendar alerts go only to you.

## 8. Deploy to a VPS or AWS (instead of your PC)

| Option | Cost | Notes |
|---|---|---|
| Hetzner / Vultr / DigitalOcean (Ubuntu, 2 GB RAM) | ~$4–6/month | Simplest, best value |
| AWS Lightsail | $5/month (2 GB) | AWS's simple option |
| AWS EC2 t3.micro / t4g.small | Free tier 12 months, then ~$8–12 | The free tier has 1 GB RAM: add swap space before building Rust |

Steps on Ubuntu:

```bash
sudo apt update && sudo apt install -y build-essential cmake pkg-config ffmpeg git curl
curl https://sh.rustup.rs -sSf | sh -s -- -y && source ~/.cargo/env
sudo curl -L https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o /usr/local/bin/yt-dlp && sudo chmod +x /usr/local/bin/yt-dlp
curl -fsSL https://deno.land/install.sh | sh   # yt-dlp uses Deno for YouTube
git clone https://github.com/<you>/dapan.git && cd dapan
cargo build --release
```

Then:
1. Copy `.env` (and `data/dapan.db` to keep reminders) from your PC with `scp`, not through git.
2. Create `/etc/systemd/system/dapan.service`:

```ini
[Unit]
Description=Dapan Discord bot
After=network-online.target

[Service]
WorkingDirectory=/home/ubuntu/dapan
ExecStart=/home/ubuntu/dapan/target/release/dapan
Restart=always
RestartSec=5
Environment=PATH=/usr/local/bin:/usr/bin:/bin:/home/ubuntu/.deno/bin

[Install]
WantedBy=multi-user.target
```

3. Start it: `sudo systemctl enable --now dapan`. Watch the log with `journalctl -u dapan -f`.

Watch out for:
- **Run only one copy per token.** Stop the PC version first (`scripts\uninstall-autostart.ps1`); two copies would answer every command twice.
- **YouTube often blocks server IPs** ("Sign in to confirm you're not a bot"). Home internet avoids this. On a server, yt-dlp needs your YouTube cookies.
- **Local voice on a server** needs a GPU instance, which costs much more. Leave `TTS_LOCAL_URL` empty there and Dapan uses Microsoft's voice.
- **Firewall:** voice only uses outgoing connections, so only SSH needs to be open.

## 9. Linux server with automatic deploys

Every push to `main` runs `.github/workflows/ci-deploy.yml`:
1. **test** (GitHub's servers): `cargo clippy` and `cargo test`.
2. **deploy** (a self-hosted runner on the server, label `dapan`): only if the tests pass. It resets `~/apps/dapan` to the pushed commit and runs `scripts/deploy.sh`, which builds, restarts Dapan, and fails the run if Dapan isn't running 15 s later. If the build fails, the old binary keeps running.

There's no `pull_request` trigger on purpose: the repo is public, and code from forks must never run on the server.

One-time server setup (Ubuntu):

```bash
sudo apt install -y build-essential cmake pkg-config libopus-dev ffmpeg git curl python3-venv python3-dev
sudo loginctl enable-linger $USER     # user services start at boot, without logging in
curl https://sh.rustup.rs -sSf | sh -s -- -y && source ~/.cargo/env
# yt-dlp in ~/.local/bin and Deno in ~/.deno/bin (the service's PATH includes both)
git clone git@github.com:<you>/dapan.git ~/apps/dapan && cd ~/apps/dapan
cp .env.example .env && nano .env
scripts/install-linux.sh && scripts/deploy.sh
```

Then add a runner: repo **Settings → Actions → Runners → New self-hosted runner**, download it to `~/actions-runner`, run `./config.sh --url … --token … --labels dapan`, and run `run.sh` as a user service (`~/.config/systemd/user/actions-runner.service`).

Day-to-day:

```bash
journalctl --user -u dapan -f                 # bot log
journalctl --user -u dapan-tts -f             # local voice log
systemctl --user restart dapan                # restart, e.g. after editing .env
systemctl --user status dapan dapan-tts actions-runner
```

**Local voice on Pascal GPUs (GTX 10xx):** PyTorch's CUDA 12.8 build doesn't support them. Use the CUDA 12.6 build instead: `--index-url https://download.pytorch.org/whl/cu126`.

## Commands

| Command | What it does |
|---|---|
| `/play <link or song name> [autoplay]` | Play from YouTube or Spotify. `autoplay: True/False` turns autoplay on or off for this server (default: `AUTOPLAY` in `.env`) |
| `/skip` `/stop` `/pause` `/resume` | Control playback |
| `/queue [page]` `/nowplaying` | Show the queue (10 songs per page, with loop/autoplay status) or the current song |
| `/remove <n>` `/move <from> <to>` `/skipto <n>` | Remove, reorder, or jump to song *n* (numbers from `/queue`) |
| `/shuffle` `/clear` | Shuffle the songs waiting, or remove them (the current song keeps playing) |
| `/loop off/track/queue` | Repeat nothing, the current song (until `/skip`), or the whole queue |
| `/autoplay [on/off]` | When one song is left, Dapan queues a related one from YouTube's Mix (no repeats of recent songs, nothing over 15 min) and posts it here (`/ap`) |
| `/volume <0-200>` | Set the volume |
| `/join` `/leave` | Join or leave voice (the bot also leaves after 5 minutes idle) |
| `/say <text> [giong]` | Speak the text in voice chat. `giong` picks the voice for this message (type a few letters, accents optional; 🎲 = random). Left empty, it uses your `/voice` choice |
| `/voice [giong]` | Save your voice for `/say` and auto-read messages (`random` = a new voice each time, `default` = back to `TTS_LOCAL_VOICE`). Empty = show your voice and the list |
| `/ttschannel true/false` | Read every message in this channel aloud (while you're in voice) |
| `/weather [city]` | Show the weather (no city = your home city) |
| `/remind <when> <what> [doc_to]` | Set a reminder: `10m`, `2h`, `1h30m`, `14:30`, `mai 8:00`, `25/12 09:00`. For the bot owner it is also read aloud on the server's speakers (`doc_to: False` = message only) |
| `/reminders` `/remind-delete <id>` | List or delete your reminders |
| `/calendar` | Show today's and tomorrow's schedule (private) |
| `/routine add <noi_dung> [moi] [khung_gio] [doc_to]` | Repeating reminder, written naturally: `uống nước mỗi 30min`, `đứng dậy vận động sau mỗi 1h`, `nghỉ mắt mỗi 20p`. `moi` sets the interval if it isn't in the text; `khung_gio` limits it to hours like `08:00-22:00` (default `ROUTINE_HOURS`, `all` = around the clock). For the bot owner it is also read aloud on the server's speakers (`doc_to: False` = message only). Only its newest nudge stays in the channel: each one deletes the one before (pausing or deleting the routine removes the last) |
| `/routine list` `/routine delete <id>` | List or delete your repeating reminders |
| `/routine pause [id]` `/routine resume [id]` | Pause or resume one, or all when the id is left out (resuming counts from now) |
| `/routine test [cau]` | (Bot owner) Read a sentence aloud on the server's speakers, to check the sound |
| `/movies setup [channel]` `/movies test` `/movies off` | (Bot owner) Pick the channel for new-movie posts from Jellyfin, send a sample post with the newest movie, or turn the posts off |
| `/tasks` | What Dapan is doing now, and how long recent tasks took, step by step (🐢 = slower than 5 s) |
| `/help` `/ping` | |

## Automatic notifications

These go to `NOTIFY_CHANNEL_ID` and/or a DM to `OWNER_USER_ID`:

- **Every morning** at `MORNING_TIME`: the weather forecast and today's schedule.
- **Every hour**: a check of the next 3 hours for heavy rain (≥10 mm/h), storms or heat (≥37°C). Each kind of alert is sent at most once a day.
- **Calendar**: a reminder `REMIND_BEFORE_MIN` minutes before each event, and another when it starts.

**New movies (Jellyfin)** go to the channel picked with `/movies setup` (or, if none, `MOVIE_CHANNEL_ID`, then `NOTIFY_CHANNEL_ID`). Create an API key in Jellyfin → Dashboard → API Keys and put it in `JELLYFIN_API_KEY`. Dapan checks Jellyfin every minute and posts each new movie with its poster, and new episodes grouped by series (more than 5 movies at once become a single list). The first run only records what is already in the library, so nothing old is posted. Set `JELLYFIN_PUBLIC_URL` to make the titles link to the movie in Jellyfin.

## Laptop speaker (spoken reminders)

The owner's `/routine` reminders play a short chime and then the reminder in Dapan's voice (local VieNeu or Edge, same as in Discord) on the speakers of the machine the bot runs on. Audio goes straight to ALSA through FFmpeg, so no desktop or PulseAudio is needed.

- Your user must be able to open the sound card. If `/routine test` says it can't play, run `sudo usermod -aG audio $USER` and restart the services (or reboot).
- If it plays but you hear nothing, the card is probably muted. Linux brings it up muted at 0% after every boot unless something restores it. Install `alsa-utils` (`sudo apt install alsa-utils`): Dapan then sets `SPEAKER_MIXER` (default `Master`) to `SPEAKER_MIXER_LEVEL` (default 100%) and unmutes it before each announcement. `alsamixer` shows every control.
- Each announcement is worded at random ("Tới giờ uống nước rồi nè!", "Đừng quên uống nước nha!", …) and uses a random local voice (`SPEAKER_VOICES`, default every VieNeu voice, never the same one twice in a row). All of its sentences use that voice, and announcements still play one at a time.
- `SPEAKER_DEVICE` picks another output (`aplay -L` lists them), `SPEAKER_VOLUME` sets the loudness.
- Reminders from other people are only posted in Discord, never spoken in your room.

## Development

```powershell
cargo test                       # offline unit tests
cargo test -- --include-ignored  # also tests Edge TTS + Open-Meteo for real (needs internet + ffmpeg)
cargo clippy
```

Code layout: `src/music` (playback and Spotify/YouTube link handling), `src/tts` (voice: `local.rs` VieNeu client, `edge.rs` Microsoft, `split.rs` sentence splitting), `src/weather`, `src/calendar` (iCal + reminders), `src/tracker.rs` (/tasks timings), `src/scheduler.rs` (background jobs), `src/movies.rs` (new-movie posts from Jellyfin), and `tts-server/` (the Python VieNeu server).

### Notes

- **Spotify** doesn't let bots stream its audio, so Dapan reads each song's name from Spotify and plays it from YouTube. Spotify-made playlists (such as *Today's Top Hits*) can't be read with an app key.
- **TTS**: Microsoft's service drops the connection when pitch is set in the request, so Dapan requests the normal voice and raises the pitch with FFmpeg instead (`TTS_PITCH`).
- **Long text**: up to 2000 characters. Text is split into sentences of up to about 200 characters. The next sentence is generated while the current one plays, so there's no long silence and nothing is cut off.
- **`vendor/msedge-tts`** is a patched copy of the `msedge-tts` crate. It sends timestamps and cookies the same way the reference *edge-tts* client does. Without that, Microsoft's service randomly refuses about half of all requests. Search for "Patched for dapan" to see the changes.
- **iCal recurring events**: DAILY, WEEKLY (with BYDAY), MONTHLY and YEARLY are supported, along with INTERVAL, COUNT, UNTIL, EXDATE and edited single occurrences. More complex rules (for example "second Tuesday of the month") only notify for the first occurrence.
