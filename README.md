# Waddle

Your AI DJ copilot. Describe the set you want ("liquid DnB, start mellow, build to rolling"), and your Claude picks the tracks, orders them by tempo, key and energy, and plans every transition. A native audio engine then performs the mix on the beat.

## Download

[Download Waddle for Mac](https://github.com/hackyguru/waddle/releases/latest/download/Waddle-apple-silicon.dmg) (Apple silicon, macOS 13.3 or newer), open it and drag Waddle to Applications. To use the AI DJ, [Claude Code](https://claude.com/claude-code) must be installed and signed in.

## Run from source

Prerequisites: Rust (stable), Node 20+ and pnpm. To use the AI DJ, [Claude Code](https://claude.com/claude-code) must be installed and signed in.

```sh
pnpm install
pnpm tauri dev      # development
pnpm tauri build    # .app / .dmg in src-tauri/target/release/bundle
```

1. Click **+ Add music folder**. Each track is analyzed locally for BPM, beat grid, downbeats, key (Camelot), energy and phrase sections.
2. Type a brief in the **AI DJ** panel and press **Mix it**. The app runs your Claude Code headless, using your existing login; no API key is needed.
3. While the set plays, steer it ("more energy", "switch to jungle"). When the queue runs low, the app calls Claude again to extend the set.

## Website

The landing page is a Next.js app in `web/` (`cd web && pnpm install && pnpm dev`, then http://localhost:3000). On Vercel, set the project's **Root Directory** to `web`. It is its own Vercel project, hosted at waddle.hackyguru.com.

## Releasing

`release/build.sh` builds, signs, notarizes and packs `release/out/Waddle-apple-silicon.dmg`. It needs a Developer ID Application certificate and a saved notarization login (see the top of the script). Raise `version` in `src-tauri/tauri.conf.json` first, and keep the file name: the download links point at it.

## Play this next

During a set you can pick the next track yourself:

- **Next / Now buttons** on any track. **Next** mixes it in at the playing track's outro. **Now** mixes it in at the next 8-bar phrase.
- **Drag a track onto the idle deck**, or load it there with the 1/2 buttons (or the controller's LOAD button).
- **Ask:** "play High On Life next" in the AI box. Your Claude finds it and plans the transition.

The track jumps to the front of the queue and a transition is armed immediately. If the tempos are within the sync range, the tracks are beat-matched and blended. A bigger jump, like liquid DnB at 174 into a 128 BPM track, uses an **echo out** or **brake** (vinyl stop), so the incoming track drops in on its downbeat at its own tempo. If Claude is available, it then refines that transition in the background before it fires.

## Deck queues, segments and repeat (layering)

Besides the AI set (one shared queue across both decks), each deck can run **its own queue**: a list of whole tracks or **segments** (bar ranges).
When the current item ends, the next one crossfades in **on the same deck**, beat-matched and bar-aligned to the other deck.

Example: a techno bed on deck 1 with **⟲ repeat** on, and five vocal tracks (or just their choruses/drops) queued on deck 2.

- **Add a track to a deck:** drag it onto the deck (or its queue panel), press **1** / **2** on the track, or use the controller's LOAD.
  - If the deck is empty, the track goes straight onto it, ready to play.
  - Otherwise it joins that deck's queue. Drag rows to reorder them, or across to the other deck.
- **Press ▶:** if the other deck is playing, the track waits for the other deck's next bar and comes in beat-matched on that downbeat. If nothing else is playing, it starts right away.
- **Blending:** each queued track blends in by itself before the current one ends. The queue panel says in plain words what happens next ("Next blends in 2:47").
- **✂ segment picker:** queue just part of a track. Drag across the waveform (snaps to 4 bars, ⌥ for single bars) or click a section, and pick the blend length.
- **⟲ Repeat** loops the current track (first downbeat → last full bar) or segment seamlessly. While it's on, that deck's queue waits.
- **Tempo:** items are synced to the other deck within ±12% (or your sync range if wider). Items further away play at their own tempo.
- Using deck queues pauses the autopilot. Starting an AI set clears deck queues and repeat.
- **MCP:** `deck_queue_add` (whole track, `start_bar`/`end_bar`, or `section: "drop 2"`), `deck_queue_remove`, `set_repeat`, `deck_play`. Ask your AI: "loop this techno track and layer the choruses of my vocal tracks on deck 2".

## The AI DJ box and the AI cursor

Type anything into the AI DJ box. Your Claude Code receives it, along with what's on each deck, and does one of two things:

- **Exact instructions are carried out literally.** For example: "play A on deck 1 and transition B, C, D one by one on deck 2 with beats matched". It finds the tracks, puts A on deck 1 and B, C, D in deck 2's queue, presses play on deck 1, and brings deck 2 in beat-matched on the next 16-bar phrase. It adds nothing you didn't ask for.
- **A vibe builds a set.** For example: "liquid DnB, mellow to rolling" or "more energy".

**The AI cursor acts out every AI action on screen:**
- it types into search;
- it grabs the track row and drags it onto the deck;
- it presses ▶ or ⟲;
- during an AI transition, it rides whichever knob or fader is moving.

The app waits for each gesture to finish before applying it, so a track lands on the deck exactly when the cursor drops it. This also works for any MCP client, such as your own Claude Code session. When the window isn't visible, actions apply instantly without the animation. You can turn the cursor off under Preferences → AI.

## Controllers and preferences

- **Pioneer DDJ-FLX4 / DDJ-400** work out of the box. Plug the controller in over USB and it's detected within about 2 seconds. Supported: play, CUE (rekordbox-style: set, return, and hold to preview), sync, jog nudge and scratch (SHIFT + jog to search), tempo slider, EQ, filter, channel faders, crossfader, headphone cue and mix, browse and load, and 8 hot cues per deck with LED feedback. The message map comes from Mixxx's open-source FLX4 mapping, including the controller's 200 ms keepalive.
- **Pioneer DDJ-200** works out of the box over USB or Bluetooth. Supported: play, CUE, SHIFT + CUE to the start, sync, jog nudge and scratch (SHIFT + jog top to search, SHIFT + jog ring to browse the library), tempo slider, EQ, the CFX knob as the filter, channel faders, crossfader, headphone cue, the MASTER button (headphones switch between cue and master), SHIFT + headphone cue to load, and 8 hot cues per deck (SHIFT + pad clears) with LED feedback. The message map comes from Mixxx's open-source DDJ-200 mapping. The DDJ-200 needs no keepalive.
  - **Bluetooth:** pair it once on the Mac in Audio MIDI Setup (Window → Show MIDI Studio → Bluetooth), then it shows up as an ordinary MIDI device and Waddle connects to it like a USB one.
  - **No sound card:** the DDJ-200 has no audio outputs, so audio stays on your current output (Mac speakers or an audio interface) and the "audio follows the controller" switch below doesn't apply to it. Headphone cue needs an output device with 4 channels.
- **Denon DJ Prime Go** (experimental) works in its **Computer Mode** over USB. Supported: play, CUE, sync, jog nudge and scratch (touch the top to scratch), tempo fader, EQ, the SWEEP FX knob as the filter, channel faders, crossfader, headphone cue, the CUE MIX knob as headphone mix, browse knob and press, LOAD 1 / LOAD 2, and 8 hot cues per deck (SHIFT + pad clears) with pad colours. The message map comes from an unmerged community Mixxx mapping ([mixxx#12047](https://github.com/mixxxdj/mixxx/pull/12047)) that Mixxx hasn't reviewed, so some controls may need a fix after testing on the hardware.
  - **Sound card:** the Prime Go has its own, so "audio follows the controller" applies to it like a DDJ. Which of its outputs carry master and headphones over USB is not yet confirmed on hardware.
  - **Bluetooth:** the Prime Go's Bluetooth is believed to be an audio input for playing music into it, not MIDI, so use USB (not yet confirmed).
- **Preset choice:** Preferences → Controller → Mapping preset is **Auto** by default and picks the preset from the device name (FLX4 / DDJ-400, DDJ-200, Prime Go, otherwise MIDI Learn only). Pick a preset by hand if your controller shows up under another name.
- **Audio follows the controller (like rekordbox):** when a controller with a sound card (a DDJ or the Prime Go) connects, the master moves to its outputs 1–2 and the headphones to 3–4, and a message offers **Undo**. Unplugging restores your previous output without stopping playback. You can turn this off in Preferences → Controller. If any output device disappears mid-set, the engine reopens it or falls back to the system default.
- **Any other MIDI controller:** Preferences → Controller → MIDI Learn. Custom mappings override the preset.
- **Manual takeover:** touching a knob or fader during an AI transition hands that control to you for the rest of the mix.
- **Preferences (⌘,)** has these tabs:
  - **Audio:** output device, sample rate, buffer size and latency, master and headphone output channels, limiter. A one-click button sets up the controller's sound card (master on 1–2, headphones on 3–4).
  - **Controller:** device, preset, jog sensitivity, MIDI monitor, MIDI Learn.
  - **Mixing:** sync range, tempo slider range, default transition, quantize.
  - **Library:** BPM detection range, re-analyze.
  - **AI DJ:** auto-extend, Claude model.

Settings are stored in `~/Library/Application Support/app.djpenguin.desktop/settings.json`. Cue and hot cue points are saved per track in the library.

## Connect any AI (MCP)

The app runs an MCP server at `http://127.0.0.1:7337/mcp`.

```sh
claude mcp add --transport http waddle http://127.0.0.1:7337/mcp
```

Tools: `library_overview`, `search_library`, `get_tracks`, `set_brief`, `queue_tracks`, `plan_transition`, `start_set`, `get_status`, `skip`, `set_tempo`, `say`, `import_music`, `stop_set`.

## How it works

```
 Claude (plans, seconds)          Director (50 ms)               Audio engine (sample-accurate)
 ───────────────────────          ────────────────               ──────────────────────────────
 search → order → plan  ──MCP──▶  queue, plans, preload  ──cmd──▶ 2 decks → EQ/filter/echo → mix
                                  arm next transition            fires plan on the beat grid
                                  fallback picker if AI is slow  automation lanes in beats
```

- **The AI is never in the real-time path.** Plans are data (style, bars, bass-swap point, optional automation lanes). The engine compiles each plan to beat-based automation and starts the incoming deck inside the audio callback, compensating for overshoot within the callback block. If no plan exists, it uses a safe phrase-aligned bass swap. If the AI is slow or missing, a tempo, key and keyword matcher keeps the music going.
- **Transition styles:** `bass_swap`, `blend`, `filter_sweep`, `echo_out`, `cut` and `custom` (explicit lanes for `out|in . volume|eq_low|eq_mid|eq_high|filter|echo`).
- **Bars are the unit:** bar 0 is each track's first detected downbeat.

| Path | What |
|---|---|
| `src-tauri/src/analysis.rs` | Onset envelope, tempo (autocorrelation comb + whole-track grid fit), downbeats, key, sections, waveform |
| `src-tauri/src/engine.rs` | cpal output, decks, DSP, transition execution |
| `src-tauri/src/automix.rs` | Plan format, resolution/validation, compilation to lanes, fallback picker |
| `src-tauri/src/core.rs` | DJ state and the director loop |
| `src-tauri/src/mcp.rs` | MCP server and tools |
| `src-tauri/src/midi.rs` | Controller detection, FLX4 preset, MIDI Learn, LEDs |
| `src-tauri/src/settings.rs` | Preferences (persisted JSON) |
| `src-tauri/src/agent.rs` | Headless Claude Code runner and DJ system prompt |
| `src/` | React UI: scrolling 3-band waveforms, decks, mixer, browser, AI panel |

Controller testing without hardware: `cd src-tauri && cargo run --example fake_flx4 -- "90 0B 7F" "90 0B 00"` creates a virtual "DDJ-FLX4" MIDI device and sends the given messages (this example presses deck 1 PLAY).

Tests: `cd src-tauri && cargo test --lib` covers synthetic DnB and house tempo/grid detection and an offline engine transition (phase lock + handover).

## Known limits (v1)

- No keylock: tempo sync is varispeed, so pitch shifts slightly, within ±8%.
- No loops, beat jump, pad FX or sampler yet. Those pad modes do nothing on the FLX4.
- The controller preset has only been checked against the published MIDI map, not on physical hardware.
- Breakbeat genres can be detected at half or ⅔ tempo. Genre and folder hints fix common DnB cases, and the **×2** button in the browser fixes the rest.
- Vibe matching uses tags, folder names, titles and Claude's knowledge of artists. Local audio embeddings (e.g. CLAP) are the next step for untagged libraries.

## Audius (stream tracks from independent artists)

Open **Audius** in the sidebar and search (e.g. "liquid dnb", an artist name). Every result can be:

- dragged onto a deck (or its queue), just like a local track,
- sent with **1** / **2**, cut with **✂**, or saved with **+ Add**.

Adding a track streams it and analyzes it (BPM, key, beat grid, sections) in a few seconds. Audius's own BPM is often half-time, so the analysis corrects it. Audius tracks show a purple **AUDIUS** badge with the artist credited.

The AI DJ can do the same. Ask it to "play some liquid dnb from Audius" and the cursor opens Audius, types the search and adds the track (MCP tools `search_audius`, `add_from_audius`).

Notes:
- Audio is kept **in memory only** for the session, as Audius's API terms require. Nothing is written to disk; only the analysis is saved, and the track re-streams on the next launch. This needs an internet connection.
- Audius is mostly independent artists. Major-label releases usually aren't on it: buy those (Beatport, Bandcamp, iTunes) and drop the files in.
- Tracks over 15 minutes (DJ mixes) and gated (premium or follower-only) tracks are hidden.

## Removing the vocals (or the music) — VOCALS / MUSIC on each deck

Each deck has two toggles that work on the song that's playing, in place and in time:

- **Vocals**: green means you hear the singing. Click it and it turns red and struck through: the vocals fade out and the beat and music carry on. That's an instrumental.
- **Music**: click it to remove everything but the vocals. That's an a cappella.
- Click a toggle again to bring that part back.
- The setting belongs to the **deck**: it stays on for every song that plays there next (and when the queue blends from one song to the next) until you switch it back. You can set it on an empty deck too.

There's one row per song in your collection: playing it normally, vocals-only or instrumental-only is just these switches, not separate copies.

A song is separated in the background as soon as it's loaded onto a deck. That takes a few seconds (it uses the Mac's GPU and does the part you're hearing first), and a teal bar under the toggles shows progress. After that the toggles switch instantly. If you click one before the song is ready, it switches by itself when the song is ready.

You can turn the background preparation off in Preferences → Mixing → *Prepare vocals / music*. When it's off, separation starts on your first click.

The AI DJ uses the same toggles: "remove the vocals on deck 2" calls `set_deck_stems`.

## Lyrics — find a line and loop it

Waddle listens to each song's separated vocals (Whisper large-v3-turbo, on the Mac GPU) and times every word. Nothing is looked up online; it works on any song with singing.

- **Under each big scrolling waveform**, the words scroll past the playhead as they're sung.
- **Under each deck's waveform**, the lyrics run left to right on the same timeline as the waveform. Zoom with a pinch, by scrolling up or down, or with **− / + / Fit**; scroll sideways to move along the song. Zoomed out, each line is written from where it starts, as far as the next line. Zoomed in, every word sits exactly where it's sung. While the song plays and you're zoomed in, the view follows the playhead. Click to jump there; double-click the lyrics to loop that line.
- **Lyrics** on the deck opens a panel. Pick a song, type a phrase (for example *waiting for love*), and every place it's sung is listed. **Loop** puts it on this deck in whole bars (Auto picks the shortest of 1/2/4/8; or choose), beat-matched to the other deck, entering on its next bar. *Vocals only* turns the deck's music off, so just the voice repeats over the other deck. Clear the search to see all the lines; click one to jump there.
- Ask the AI DJ: *"keep repeating 'waiting for love' on deck 2 over what's playing"* (`loop_lyric`, `find_lyric`).

A song is transcribed in about 5 s, after its vocals are separated. Songs on the decks and next in their queues are done in the background. The first use sets up Whisper and downloads its model (about 1.6 GB, once). Lyrics are stored next to the stems: in the app data folder for your files, and for the session only for Audius tracks. Typos and slightly mis-heard words still match. Search for the words as they appear in the panel.

## Deck performance — loops, beat jump, slip, reverse, censor, key lock, tempo

The row under each deck's hot cues, like a DJ deck's buttons:

- **IN / OUT**: mark a loop's start, then its end. While looping, OUT moves the end to the playhead.
- **EXIT / RELOOP**: leave the loop and let the song play on, or go back into the last loop.
- **½× · LOOP n · 2×**: LOOP starts an n-beat loop (1/32 to 32 beats) from the beat you're on. Press it again to leave the loop. While looping, ½× and 2× halve or double the loop; otherwise they change n.
- **◀ 16 ▶**: beat jump back or ahead. Click the number for a bigger jump, right-click for a smaller one. While looping, the arrows move the loop itself.
- **SLIP**: loops, reverse and censor play over the song. When they end, the song carries on from where it would have been (shown as a blue line on the waveform).
- **REV**: plays backwards. **CENSOR** (hold): plays backwards, then the song comes back on time when you let go.
- **KEY**: key lock (master tempo). Changing the tempo no longer changes the pitch. The tempo readout shows 🔒.
- **Tempo fader**: drag it, use the wheel, or hold ⇧ for fine steps. Double-click resets it. The button next to it cycles the range: ±6, ±10, ±16 or WIDE.

Loops show in orange on the deck waveform, and you can drag their edges. When Quantize is on (Preferences), loops and jumps snap to the beat. The AI can use all of these too ("loop 4 beats on deck 1", "jump 32 ahead", "key lock and +3%").

## Beat FX — the FX row on each deck

Pick an effect, set its length in beats (◀ ▶), set its level, and press ON. It starts on the next beat.

- **Echo / Delay / Ping Pong / Spiral**: repeats in time. When you switch them off (or pull the fader down), the tail keeps ringing out, which gives you an echo out.
- **Reverb**: the beats set the size, from ¼ (a small room) to 16 (a huge hall). The tail rings on.
- **Flanger / Phaser**: a sweep over n beats, good for build-ups.
- **Trans**: chops the sound on and off every n beats.
- **Roll**: repeats the last n beats, starting on the next beat. The song carries on underneath.

The AI uses these too: echo outs, rolls into a drop, sweeps over a build.

## Phrasing — drops land where they should

When the AI (or autopilot) blends two songs, the incoming song starts so that its first drop lands exactly as the blend ends, and the bass swaps on that drop's downbeat. If the intro is short, the blend is shorter. The **Mix** button does the same from wherever the song is cued: if a drop comes during the mix, the bass swaps on it.

## Recording the mix — REC

**REC** in the top bar records what's playing on the master to a WAV file in *Music › Waddle › Recordings*. Click it again to stop and save, then use *Show in Finder*. The AI can start and stop it too ("record this set").

## Going live — LIVE

**LIVE** in the top bar streams the master output. Pick where:

| | What goes out | What you need |
|---|---|---|
| **Logos radio** | sound, over Tor | nothing: name a station |
| **Mixcloud, Twitch, YouTube** | sound and the live visualizer (720p) | your stream key |
| **Kick** | same | stream URL and key, from your Kick dashboard |
| **Icecast** (also AzuraCast) | sound (MP3) and song titles | server, mount and source password |
| **Other (RTMP)** | sound and the live visualizer | any `rtmp://` or `rtmps://` address |

Logos radio and one platform can run at the same time. Only stream music you have the rights to; each platform has its own rules for DJ sets.

**Platforms** (`src-tauri/src/stream.rs`) need an encoder, ffmpeg, downloaded once when you ask for it (19 MB on Apple silicon). Keys are remembered in `stream/platforms.json` in the app's data folder, readable only by your user. If the connection drops, Waddle reconnects.

**Logos radio** (`src-tauri/src/radio.rs`) is a station in [Booth](https://github.com/xAlisher/booth-basecamp), heard in the Receiver module of Logos Basecamp.

- The download is about 635 MB, 800 MB on disk, once: the headless Logos runtime (`logosctl`), Booth's radio module and the modules it needs, each checked against a pinned checksum.
- **Public** stations are in the directory that every Receiver shows. **Private** ones need the station's name and password.
- Listeners don't see your IP address. The title of the song on air is sent along.
- The first time, the Logos network has to register the station. That took between 3 and 12 minutes when we tried it.
- The three words shown while you're live identify your station. Names can be copied, those can't.
- Apple silicon only. Waddle keeps its own copy, apart from any Basecamp on the same Mac.

Testing for real: `radio::tests::goes_live` and `stream::tests::streams` (ignored by default; see the comments above them).

## Beat grid — click the BPM on a deck

If a song's beats or bars are off (mixes drift, loops land off the beat), click its **BPM** to fix the grid:

- **Tempo:** type the BPM and press Enter, nudge it by ±0.01, or use **½ / ×2** when the analysis picked half or double speed.
- **TAP:** tap along with the beat and the editor shows the BPM. Press **Use** to apply it.
- **Move:** shift the whole grid by 1 or 10 ms.
- **Beat here** moves the nearest beat line to the playhead. **Downbeat here** makes the playhead beat 1 of a bar.

Edits are saved with the song and the deck uses them straight away, without moving the playhead. **Reset** goes back to the analyzed grid. A dot after the BPM means the grid was edited.

## Cues

- **Hot cues A–H:** right-click a lit pad to name it or give it a colour. Hot cues also show as flags on the deck waveform.
- **Memory cues:** **MEM** marks one at the playhead (on the beat when Quantize is on), and **◀ ▶** jump between them. They show as red marks under the waveform. Right-click a mark to rename it, jump to it or delete it.

## Playlists, ratings and matching

- **Playlists:** **＋** next to PLAYLISTS makes a playlist. Drag songs onto it in the sidebar, and drag rows to reorder them. Right-click a playlist to rename or delete it. A song's **⋯** menu can add it to a playlist or remove it from one.
- **Intelligent playlists:** **✦** makes a playlist whose rules pick the songs. Rules can be words, genre, artist, BPM range, energy range, keys, "mixes with" a key, minimum rating, and "at most N" (newest first). The playlist keeps itself up to date.
- **Ratings:** click the stars in the Rating column. Clicking the same star again clears it.
- **Matching:** **BPM ≈** and **KEY ≈** above the list filter to songs that mix with what's playing: within ±6% tempo (half and double time count), and a harmonic key (same, ±1, or relative major/minor).
- **The AI:** it can read and make playlists ("play my Sunset playlist", "save this set as a playlist") and rate songs.

## Sampler — ▦ SAMPLER in the top bar

16 pads that play over the mix:

- **Playing:** click a pad and it starts on the next beat. A loop starts on the next bar and follows the mix's tempo. ⇧-click stops a pad.
- **Built-in sounds:** the pads come loaded with sounds made inside the app (no sample packs needed): air horn, siren, riser, impact, kick, clap, snare roll, laser, downlifter, rewind, hi-hat, sub drop, a "hey" vocal, noise sweep, gunshot and scratch.
- **Changing a pad:** right-click it to:
  - pick a built-in sound;
  - load an audio file (up to 30 s);
  - **grab 1, 2, 4 or 8 beats of the song on a deck** as a loop;
  - set loop, on-the-beat and level;
  - empty it.
- **Saving:** the bank is saved between sessions.
- **The AI:** it uses the sampler too (a riser into a drop, an impact on it).

## DDJ-FLX4 pad modes

The controller's own pad mode buttons now work:

| Mode | Pads |
|---|---|
| HOT CUE | hot cues A–H (SHIFT deletes) |
| BEAT LOOP | ¼ ½ 1 2 / 4 8 16 32-beat loops (press again to leave) |
| BEAT JUMP | ◀1 ▶1 ◀4 ▶4 / ◀8 ▶8 ◀16 ▶16 (moves the loop while looping) |
| SAMPLER | left deck = pads 1–8, right deck = 9–16 (SHIFT stops) |
| PAD FX1 (held) | echo ½, echo ¾, ping pong, spiral / reverb, flanger, phaser, trans |
| PAD FX2 (held) | roll 1, ½, ¼, ⅛ / trans ⅛, 1/16, delay ¾, big reverb |

Pad lights show what's set or on.

## Mixing from one deck into the other — **Mix** on a deck

**Mix** (on the deck you want to bring in) mixes the deck that's playing into this one. Pick a style and a length (4 / 8 / 16 bars):

- **Blend**: a smooth crossfade with the bass swapped in the middle.
- **Bass swap**: comes in with its bass cut, then the basses swap.
- **Filter sweep**: the other deck filters away while this one opens up.
- **Echo out**: the other deck echoes out and this one drops in. Works at any tempo gap.
- **Cut**: a straight switch on the next bar.

It starts on the playing deck's next bar. When it ends, the other deck has faded out and stopped.

- If this deck isn't playing, its song comes in **from where it's cued**, beat-matched. Cue a line from the Lyrics panel or a hot cue, then Mix, and the song comes in right on that line.
- If this deck is **already playing a lyric loop** over the other deck, the loop keeps going. As the mix starts, the loop lets go and the music comes back, so that song carries on as the main track.
- Loops have **fade in / fade out** settings (click the loop badge, or use the Lyrics panel). Drag a loop's edges on the waveform to resize it, and use ✕ on the badge to leave it.
- Ask the AI DJ: *"now bring Waiting For Love in properly"* (`mix_to_deck`).

## Stems and genre flips ("make these songs DnB")

Genre flips are done by the AI DJ. It saves the retimed vocals as hidden helper tracks: they don't show in your collection, but they play from its queues with a **VOCALS** / **INSTR** badge on the deck. The vocals are retimed to the bed's tempo with the pitch kept (key lock), and shifted up to ±3 semitones into a compatible key, with formants kept so voices don't sound chipmunked. Vocal helpers get sections based on where the singing is: `intro`, `verse`, **`hook`** (the chorus), `break` and `outro`.

Ask it, for example *"make Bloodline, Hey Brother and Waiting For Love DnB"*. It will:

1. pick a drum & bass bed and turn its vocals off;
2. make vocal stems of the songs at the bed's tempo and key;
3. loop the bed's drop on deck 1;
4. queue each song's hook on deck 2, beat-matched and blended one after another.

How it works:
- Separation uses **Demucs** (htdemucs) in a Python environment that the app creates once with `uv`, or with Xcode's `python3` if uv isn't installed. Setup downloads about 300 MB.
- Separating a song takes **a few seconds** on the Mac's GPU (about a minute on CPU-only machines), at low priority. The result is cached in `stems/` in the app data folder.
- For Audius tracks, stems only last for the session (temp folder), as the Audius terms require.
- Retiming uses **Signalsmith Stretch** (MIT) when the stem loads, about 1 s per track. Stems take their beat grid from the source song, so they stay locked to the bar.
- `feel` chooses full-time or half-time. The default is whichever needs the least stretch: 128 → 174 is +36% full-time, 100 → 87 half-time.
- MCP tool: `make_stems {track_ids, part, target_bpm, feel, match_key_of, semitones}`.

## Getting tracks onto a deck: play now vs. queue

| You want… | Do this |
|---|---|
| **Play it on a deck now** | Drag it onto the **deck** (the top part, labelled "▶ Play on Deck N now" while you drag), or **⇧-click** a song's **Deck 1** / **Deck 2** button. If the deck is playing, the new track blends in on the beat right away (2 bars). If it's stopped, the new track replaces what's loaded, ready for ▶. |
| **Play it after the current one** | Drag it onto the deck's **Up next** panel, or click a song's **Deck 1** / **Deck 2** button. If the deck is empty, it goes straight onto the deck. |
| **Skip to the next queued track** | **⏭ Next** in the Up next header. |
| **Jump to a specific queued track** | **▶** on that row in the queue. |
| **Reorder or move between decks** | Drag queue rows. Dropping a row onto a deck plays it now. |

The AI has the same controls: `deck_queue_add` with `now`, and `deck_skip`.

Each song row has **Deck 1 · Deck 2 · ✂ Part · ⋯**. The ⋯ menu holds the less common actions: AI set next/now, AI queue, the ½×/2× tempo fix, and remove. Each deck has **CUE · PLAY · SYNC**, then **Loop · Vocals · Music · Eject**, then hot cues A–H. Below that, **Up next** lists what plays after the current song.

## License

Waddle is open source under the [GNU AGPL-3.0](LICENSE). If you distribute a modified version, or let people use one over a network, you must share its source under the same license.

Credit is required: keep "Based on Waddle by hackyguru" with a link to this repo, as set out in [NOTICE](NOTICE).
