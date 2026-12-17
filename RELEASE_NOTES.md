# Release notes

## Murmela 1.5.0: times and dates as numbers, faster meetings, keys that stay on your Mac

### Writes it the way you would
- Spoken times and dates become digits: "at nine thirty" turns into "at 9:30", "September twenty second" into "September 22nd", "um neun Uhr dreißig" into "um 9:30 Uhr". In English, German, Spanish and French, and only where the words around a number make it a time or a date. File transcripts stay word for word.
- Drag an audio or video file anywhere over Murmela's window and it opens Files and queues it.

### Better translations
- Argentinian Spanish sounds Argentinian: translations no longer use words from Spain, or words that are rude in Argentina, such as "coger", "coche", "zumo", "ordenador" or "vosotros". This also applies to rewrites and to the alternatives you get when you click a word.
- When you dictate a translation to one person you address formally, or to several people, the translation keeps that: now also in Italian, Brazilian Portuguese, Dutch, Polish, German and Spanish, not only in French and Argentinian Spanish.

### Faster meetings
- VibeVoice transcribes long recordings faster and with about 3 GB less memory, at the same accuracy. A 10-minute meeting took 270 seconds instead of 357 on an M3 Pro. Your installed copy gets faster too.
- New VibeVoice downloads are the 6-bit version, faster still (222 seconds for the same meeting). The 8-bit copy you have keeps working.

### Licenses that never call home
- New license keys start with MURMELA- and are checked on your Mac. Adding one makes no connection at all, and one key works on all your Macs. Keys bought earlier keep working.
- Settings → License: "Remove from this Mac" for new keys, and practice licenses show the practice's name and how many Macs they cover.
- A friend's invite now brings 3 months of Pro as a key by email.

### Smaller things
- The "Share a thought" card appears only once you use Murmela regularly, and asks at most twice.
- Setup no longer suggests Qwen if you switch languages mid-sentence: Live dictation handles that better.

## Murmela 1.4.0: much faster, on your Mac's graphics chip

### Faster
- Qwen, MOSS and Whisper now run on your Mac's graphics chip. A Qwen dictation is ready about 0.7 seconds after you let go instead of 2.5, and long files are transcribed about five times faster. MOSS transcribes files with speakers about 13 times faster and needs less than half the memory. Whisper is ready in 0.7 seconds instead of 1.3.
- Get the new Qwen (1.7 GB) and MOSS (1 GB) in Settings → Engines. Your older copies keep working until you delete them; their cards say when that's safe.
- The record button on the Dictate screen can now use Live dictation: your words appear while you speak, and the text is ready about a quarter of a second after you stop. Recordings longer than five minutes are finished with Qwen or Whisper when you stop.
- A file being transcribed with Qwen, MOSS or Whisper pauses while you dictate, so the dictation is as quick as ever, and the file carries on afterwards.
- Several engines can download at the same time. An interrupted download picks up where it stopped.

### More accurate text
- New, optional: Cohere Transcribe writes Live dictation's text again after you let go, with about a quarter fewer mistakes, for about 0.3 seconds more. In long dictations it writes while you speak, so even a four-minute dictation is ready in about a second. Download it (2 GB) in Settings → Advanced → Live dictation tuning.
- Filler words such as "uh", "um", "äh" and "euh", and stutters like "the the the", are removed from dictations. File transcripts stay word for word. Switch it off in Settings → Dictation.
- Dictations longer than 30 seconds get paragraphs. If you like, Murmela adds a space after pasted text.
- Dictionary: terms that were heard close to how they sound are corrected too ("Correct close matches"). Select a word in a transcript or in your last dictation and choose "Always write it as …" to teach Murmela a spelling in one step.
- Cleaner sound from 48 kHz microphones: Live dictation makes about 10% fewer mistakes. When one input of your microphone carries your voice, Murmela uses that one alone.
- Speak a language that Live dictation and Qwen don't know, such as Hebrew, Catalan or Norwegian? Pick it under Settings → Dictation → Language you speak, and Murmela offers Whisper Turbo for it.

### Fewer surprises
- Murmela now knows whether the app you dictate into really took the text. If it didn't, the pill says "Copied · Paste manually" instead of "Pasted", and the text stays on your clipboard.
- Pasting no longer freezes Murmela's window, works with keyboard layouts such as Dvorak, and the pill shows over full-screen apps. Text Murmela pastes is marked as private, so clipboard managers that respect this leave it out.
- If Live dictation fails, your recording is transcribed with Qwen or Whisper instead of being lost.
- A press of the dictation key while Murmela is still writing is kept and starts right after. Recordings longer than 10 seconds need Esc twice to be thrown away.
- When a password field or an app like 1Password blocks Esc, the pill says so. It also names the microphone when Murmela uses a different one than last time.
- Library: delete old dictations automatically after a day, a week, a month, three months or a year (Settings → General).
- Send feedback can include a diagnostics report about your setup. It is off by default and shown in full before you send; it never contains recordings, text or Dictionary terms.
- Translation: German or English dictations into French or Argentinian Spanish use the formal or plural form when you clearly speak that way, and times like "7.30" are no longer rejected when they become "7:30".
- The welcome setup picks up where it was after Murmela quits, offers to open Murmela at login, and offers Right Option on keyboards without a 🌐 fn key.

## Murmela 1.3.3: quicker, lighter

- Whisper transcribes about 20% faster, in dictation and for files, with the same accuracy.
- The dictation pill appears the moment you press the shortcut, instead of a moment later.
- Murmela wakes up much less often while it waits in the menu bar, which is easier on your battery.
- On Macs with less than 16 GB of memory, Live dictation releases its models (about 1.4 GB) after 10 minutes without a dictation, and loads them again on your next press. From 16 GB they stay ready, as before.
- With translating selected text switched off, Murmela starts one background process fewer.
- File transcription: the time left now counts down smoothly instead of jumping, and identifying speakers has its own part of the progress bar.
- Deleted transcripts and translations are now overwritten in Murmela's library file, not just marked as free space.
- Settings: the Languages tab is now called Translation, and Language you speak has moved to Dictation.

## Murmela 1.3.2: give 3 months, get a year

- Invite a friend from Settings → License: they get 3 months of Murmela Pro for free, and 20% off if they keep it.
- When a friend buys, you get a year: a year of Pro on Free, another year of updates on Pro, or a year to give away on Lifetime. A friend who starts the free trial earns you a month (up to 6 a year).
- Rewards arrive by email as keys that add their time to the key you have, instead of replacing it.
- A trial shows its days left in Settings → License, and when it ends, Murmela goes back to Free and everything you made stays.
- Getting your invite link sends only the email address you give for rewards (and a first name, if you like) to murmela.com, only when you press Get my link. It appears in Settings → Network activity.

## Murmela 1.3.1: tell me what to build, and get early access

- Send feedback from the menu bar menu or Settings → About: one box, dictate it if you like. I read every message myself, and you get a reply if you leave your email.
- Everyone who sends feedback becomes a Murmela Insider: turn on Early access in Settings → About to get new features before everyone else, and dress Mela in her Aurora look, made only for Insiders.
- If you like, you can be thanked by name in Murmela's credits.
- Feedback is the only thing Murmela ever sends that you wrote, and only when you press Send. It goes to murmela.com and appears in Settings → Network activity, like every other connection.

## Murmela 1.3.0: translate what you select, anywhere

- Translate selected text in any app: press ⌘C twice and the translation appears in a small window by the pointer, while the app you are in stays in front. Copy it, edit it in Murmela, or replace the selection with it. Pause or turn off ⌘C twice from that window or in Settings → Languages.
- The Translate screen can put a translation straight back into the app you came from with Insert into… (⌘⇧↵), and starts with text you have just copied elsewhere.
- Pro: click a word in the small window's translation to choose another one, with Undo.
- VibeVoice: long recordings no longer fail with "The engine got stuck repeating itself". When the engine gets stuck, Murmela carries on after the last finished sentence instead of starting over, and a stuck moment no longer costs the whole recording.
- VibeVoice: noise, music and other sounds are no longer listed as lines without a speaker, and no longer mark transcripts as needing review or speaker labels as failed. Speech it could not make out appears once per passage as "[Unclear audio 12:10–12:31]".
- Calls: the other person, faintly heard through your microphone, is no longer listed under your name.

## Murmela 1.2.4: updates without admin rights

- Updates install without an administrator password, also on Mac accounts without admin rights, as is common on company Macs. If Murmela still can't update itself where it is, it offers to install the new version in your own Applications folder.
- Murmela now tells you when a new version is out and downloads it only when you click Download update. If an update can't be installed, the banner stays and says why.
- If updating from 1.2.3 or earlier fails on an account without admin rights, download Murmela once from murmela.com. Later updates then install by themselves.
- No more "Murmela wants to control System Events" prompt: Murmela no longer needs that permission.
- macOS now asks for the microphone in the welcome setup instead of at the first start, and the setup ticks it off by itself once it is allowed.
- The welcome setup can download several speech engines, one after the other. A translation engine waits its turn instead of failing.
- Fixed: in the welcome setup, "Download and continue" for translation seemed to do nothing, because the Gemma terms opened hidden behind the setup.

## Murmela 1.2.3: a friendlier first start

- Fixed: on a Mac that had not yet allowed Accessibility, Murmela could stop at "Murmela couldn't start". It now starts normally and asks for the permission in its setup.
- The welcome setup explains what Murmela needs before anything happens, and asks before downloading a speech engine. It shows each engine's size and the free space on your Mac.
- The translation step starts with one question: do you want Murmela to translate what you dictate? If not, it is skipped.
- Small "?" buttons explain settings that were hard to follow, such as speaker labels, the three engines, pasting and Accessibility, and the two translation engines. "Speakers" is now called "Who's speaking".
- The sidebar now runs edge to edge in the window.

## Murmela 1.2.2: your first word, every time

- Dictation records from the moment you press the shortcut. Before, the microphone took about a second to open, so the first word or two were often lost or wrong.
- The start sound now plays only once Murmela is really recording, and it is shorter. If you are already speaking when you press, it stays quiet so it does not land on your first word.
- Dictation starts and finishes faster when volume ducking is on.

## Murmela 1.2.1: steadier file transcription

- The progress bar for a file starts moving right away and says what Murmela is doing: loading the model, finding pauses, transcribing, matching speakers. The time left is more accurate too.
- File transcriptions start about 10 seconds sooner, whichever engine you use.
- VibeVoice: fixed long recordings that failed with "File transcription worker stopped advancing for ten minutes". The engine could get stuck repeating one word; Murmela now notices at once and transcribes that part again.

## Murmela 1.2: Mela, and dictation in Translate

- Meet Mela, an optional little glass marmot. She peeks over the dictation pill and in the corner of the window, and follows what Murmela is doing: her ears rise while the microphone is on, she holds up the flag of a new target language, and she covers her eyes whenever your notes are on screen. She is off until you switch her on in Settings → Appearance & feedback, and Serious mode keeps her away.
- Translate: press the microphone in the source box to dictate the text you want translated. Your words appear as you speak and are translated when you stop.
- VibeVoice transcribes long recordings in parts, so a 40-minute file no longer runs the Mac out of memory, and each speaker keeps the same label across the whole file.
- When a file transcription fails, Murmela now says why, for example when the Mac ran out of memory, and the notification opens the file list.
- Fixed: the Translate screen showed the engine used last instead of the one chosen in Settings.

## Murmela 1.1.1: dictate into nine languages, and Pro for $19

- Translate while you dictate now covers all nine languages: English, German, French, Spanish, Argentinian Spanish, Italian, Brazilian Portuguese, Dutch and Polish. Choose the ones the language shortcut switches between in the new Settings → Languages.
- Hold 🌐 and press → or ← to switch language, at any pace. Keep holding and speak: the dictation comes out in the new language. If you already speak the chosen language, your words are pasted unchanged.
- The welcome setup asks which languages you want to translate into, downloads the recommended engine by itself and lets you practise the 🌐 key. Run it again any time from Settings → General.
- Live dictation is no longer experimental.
- The network activity log stays compact and can be exported as a text file.
- New: Murmela Pro for $19, with a year of updates. The version you have keeps Pro for good after that year. Lifetime stays $49 for the first 500 founders, and existing keys stay Lifetime.
- Fixed: the language shortcut did nothing while "Translate while you dictate" was off, without saying so. Settings now says so.

## Murmela 1.1: calls and meetings

- A new look for macOS 26: Liquid Glass sidebar, buttons, menus and dialogs, with Apple's system colours and San Francisco type. With Reduce Transparency on, Murmela uses solid surfaces.
- Record a call or a meeting in the room and get a local transcript with speakers. On a call, your microphone is "You" and the call's sound is "Other side"; nothing leaves your Mac. Recording a call's sound needs macOS 14.4 or later.
- The optional browser helper reads who is speaking in Google Meet, Teams and Zoom in the browser, so the other side is named. With Pro, several people on the other side are told apart and named.
- Settings → General → Network activity lists the only three places Murmela can contact (Hugging Face, GitHub, Lemon Squeezy) and logs every connection it made. There is still no telemetry.
- Murmela is now built for the Mac only, which makes the app smaller and simpler to maintain. Unused code and settings from the pre-release builds were removed.

## Murmela 1.0

The first public release of Murmela: private dictation, translation and transcription that run entirely on your Mac.

- Hold the fn key in any app, talk, and your words appear where you type. No cloud, no account, no telemetry.
- Translate as you speak, or translate typed text, in 9 languages.
- Transcribe audio and video files up to six hours, with a searchable library you can switch off.
- Murmela Pro adds speaker labels, document translation and word alternatives. Activate it with one click from your receipt email, or paste your license key in Settings → License. After activation, Pro works offline.
- Requires a Mac with Apple silicon (M1 or newer) and macOS 11 or later.

## Signed by Apple, with automatic updates

- Murmela is signed with an Apple Developer ID and notarized, so macOS opens it without security warnings.
- New versions download in the background and install when you restart or quit Murmela. You can turn this off under Settings → About.
- Before macOS asks for Accessibility access, Murmela now explains what the permission is used for.
- Existing history, settings and models move over automatically. macOS asks once more for microphone and Accessibility access.

## VibeVoice is back

- VibeVoice-ASR returns as the most accurate file engine, labelled Experimental. It is available on Apple Silicon Macs with at least 18 GB of memory, and a loaded translation model is released before it runs.
- New installs and replaced selections now prefer VibeVoice, then Qwen3-ASR and MOSS, then Whisper for files.
- The licence notices now include the Python packages bundled in the model workers.

## Licence cleanup before selling Murmela

- Removed R2T2 (NetEase model licence under Chinese law with downstream contract duties). Murmela deletes its downloaded files on the next start; saved selections fall back to an installed engine.
- TranslateGemma now asks you to accept the Gemma Terms of Use and Prohibited Use Policy before it downloads; the backend refuses the download without that agreement.
- Every model download links to its licence, and THIRD_PARTY_NOTICES.md describes the speaker-identification models' licences accurately.

## Native long-form transcription models

- Added MOSS Transcribe + Diarize 0.9B F16 for dictation and files up to 90 minutes.
- Added VibeVoice-ASR 8-bit MLX for file transcription on Apple Silicon with macOS 14 or newer; 32 GB unified memory is recommended.
- Native timestamps and speaker labels are now preserved automatically and identified as built-in in History. Explicit speaker retry still replaces them with standalone post-processing.
- Murmela vocabulary is passed as MOSS hotwords and VibeVoice context. Fixed-language settings remain informational for these automatic, code-switching models.
- Retired Whisper Tiny. Existing managed weights and partials are removed once, saved selections migrate to an installed fallback, and later manually added Tiny files are ignored.
