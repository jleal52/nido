# nido

**English** · [Español](README.es.md)

A terminal session manager built for Claude Code. Each session is a terminal running its program
(usually Claude) that keeps running when you close the terminal, and comes back when the computer
restarts: Claude picks up its conversation. You drive them from the command line, the browser or
your phone, and if you have several computers, all from one place.

**Works on Windows, macOS and Linux** (WSL 2 too).

This repository is the tool you install on each computer: the sessions, the API and the command
line (`nido …`). From a browser or a phone you use the nido web app or mobile app, paired with
your computer; everything between them is **end-to-end encrypted**.

| System | How it runs |
|---|---|
| Linux with systemd | systemd user service |
| WSL 2 (with systemd) | Same as Linux |
| macOS | launchd agent (no per-session memory limit) |
| Windows 10/11 | Task at sign-in (no `nido attach`: sessions are shown in the web and mobile apps) |

## Use it for free with nido.utebo.info

Nothing to set up: **[nido.utebo.info](https://nido.utebo.info)** is a free public hub serving
the nido web app. Your computer connects to it and you open it from any browser (or from the
mobile app), without opening ports or touching your router.

And it is **private**: the hub only relays encrypted bytes between your computer and your
devices, which are the only ones holding the keys. It cannot read your sessions, what you type
or what Claude answers. What it does see: which computers are connected (by an identifier derived
from their key, not by name), how many devices and how much traffic, the token used to send
notifications to your phone (their content is encrypted too) and the little your account needs
(see [The hub account](#the-hub-account)). The web app is served by the hub
itself: your browser keeps the version you used and warns you if it ever gets a different one.

```sh
# With nido installed (see "Install" below):
nido hub set wss://nido.utebo.info
nido pair          # prints a nido://pair?… code (valid for 10 minutes, once)
```

Open [nido.utebo.info](https://nido.utebo.info), paste the code and you're done (on Windows, the
same with `nido.exe`). To add another computer to the same place, see
[Several computers](#several-computers).

nido's messages follow your language: the web and mobile apps are in English, or in Spanish when
your browser or phone is set to Spanish. The command line is in Spanish for now.

## Usage

```sh
nido ls                          # sessions and their state
nido new api                     # a new Claude in the current folder
nido new web -- npm run dev      # any other command
nido attach api                  # attach from the terminal (Ctrl+\ to detach)
nido attach                      # pick from a list
nido stop|start|restart|rm <name>
nido new api --folder work       # logical folders, for grouping
nido mv api personal             # move to a folder (no folder: `nido mv api`)
nido import-tmux [--dry-run]     # register the Claudes running in tmux
nido accounts                    # your Claude accounts and how much each one has used
nido accounts use 3              # switch Claude (every session) to account 3
nido accounts login [3]          # sign in to a new account, or sign in to account 3 again
nido utebo                       # utebo/ia: whether there is a key, and its models
nido utebo clave [--borrar]      # set (without echo) or remove the utebo/ia key for the whole group
```

nido manages your Claude accounts: to sign in it gives you a link to Claude's page (it can be
opened in any browser, including your phone's) and you paste the code it shows at the end. If you
had cswap (claude-swap) accounts, they are imported with their numbers the first time; after that,
better not to use cswap at the same time: each would renew the sessions on its own and invalidate
the other's. With `NIDO_ACCOUNTS=off`, a nido leaves accounts alone (for a test or demo nido next
to the real one).

Instead of a Claude account, a session can use utebo/ia (like the `claude-ia` script): you choose
it when creating the session, with its model. Its Claude configuration lives apart
(`~/.claude-ia`), it does not count towards the accounts' usage and account switching leaves it
alone. The key (`sk-utebo-…`) is set once (web, app or `nido utebo clave`), kept in its own file
(it is not one of the secrets sessions ask for) and shared, encrypted, with the other computers of
the group; a computer without it imports `~/.config/claude-ia/clave` once, if it exists and
utebo/ia accepts it (whatever the group has wins over it). The session only gets it in its
environment, so everything it launches (commands, tools) has it too: that is why a privileged
session can read the screen of a utebo/ia session and answer its questions, but not type or press
keys in it (`type` and `keys`), and a utebo/ia session cannot be privileged itself. Running sessions keep the
key they started with until they restart. Removing a computer from the group does not take away
the key it already had: change the key if needed. The context window given to Claude Code is the
one utebo/ia reports for the model or, if it reports none, 128000 tokens (`NIDO_UTEBO_CONTEXT` for
another). Another server: `NIDO_UTEBO_URL` (default `https://ia.utebo.net`).

### From Windows Terminal

One profile per session, or one that asks which. In *Settings → Add a new profile*, command line:

```
wsl.exe -d Debian -- nido attach api
wsl.exe -d Debian -- nido attach
```

`Ctrl+\` detaches from the session (it keeps running); closing the tab does the same.

### Phone and browser

```sh
nido pair                        # QR code to pair a device (valid for 10 minutes, once)
nido pair --days 30              # reusable code for 30 days, only for demo machines (`--stop` revokes it)
nido phones                      # paired devices; `nido phones rm <id>` removes one
nido hub                         # status of the connection to the hub
nido hub set wss://hub.example   # use a hub; `nido hub off` removes it
nido hub test                    # test notification to your devices
```

When nido is connected to a hub, the QR code of `nido pair` is a link to the hub's web app
(`https://<hub>/app#nido=…`, the code after the `#`, which the browser doesn't send to the server):
the phone's camera opens the web app, and the nido app scans it too. Without a hub, the QR code is
the `nido://pair?…` code, for the app. `nido pair` always prints that code too, to paste it in the
app or the web app.

How it works:

- **No open ports.** nido opens an outgoing connection to a *hub*, and the phone or browser joins
  it. The hub only relays encrypted bytes and sends the notifications (whose content is encrypted
  too).
- **End-to-end encryption** with [Noise](https://noiseprotocol.org/)
  (`Noise_IK_25519_ChaChaPoly_SHA256`, and `IKpsk1` with the QR code's secret for pairing).
  Neither the hub nor anyone in between can read the sessions, the conversation or what you type.
- **Identity.** Your computer's identity is the key in `~/.config/nido/hub.key`: don't share it,
  and if it is lost you need to pair your devices again. Each device has its own key and its own
  token, and `nido phones rm` locks it out immediately.
- **At home**, if nido listens on the LAN, the phone can connect directly, over the same encrypted
  channel.

### Driving a browser (nido-chrome)

The Claude sessions of the group can drive one or more Chrome browsers (or Edge, Brave…) through
the nido-chrome extension (id `hdhakgigeopmjfmcnnnebkhgdplffnbi`): open tabs, navigate, read the
page, click, type, take screenshots. The browser doesn't need nido on its computer: it pairs and
connects like the web app, over the same encrypted channel (directly to a nido on its computer or
network, or through the hub).

```sh
nido browser pair --name Home    # code to paste in the extension's options (10 minutes, once)
nido browser ls                  # the group's browsers, connected or not
nido browser rename <id> <name>  # `nido browser rm <id>` removes one
nido mcp-browser on              # sessions started from now on get its tools; `off` (the default)
```

A paired browser can only use its own WebSocket (`/api/v1/browser`): any other route of the API
answers 403. The sessions get the extension's tools as `mcp__nido-browser__…` (Claude Code asks
for permission as with any other), plus `list_connected_browsers`, `select_browser` and
`switch_browser`; a browser paired on another computer of the group works the same.

### Several computers

```sh
nido group invite                # on a computer in the group: a code (10 minutes, once)
nido group join '<code>'         # on the new computer, connected to the same hub
nido group                       # the computers in the group; `nido group rm <id>` removes one
```

The computers in a group share which devices are authorized: a phone or browser paired with any
of them works with all of them, and removing it on one removes it on all. All computers are equal.
They sync with each other through the hub, end-to-end encrypted; the hub does not see the list
(only the identifiers, see [The hub account](#the-hub-account)). Each computer's name is the
system's, or `NIDO_NAME`.

### The hub account

Each group of computers has an account on the hub, with a name (a random one, like
`mirlo-sereno`, which you can change in the web app's "My account") and a language, which the web
app, the mobile app and the voice follow. The account creates itself: the first time a device
opens it, the hub gives it that device's language and a free name. The hub puts in one account
the computers that name each other: each nido tells it the hub identifiers of the other computers
in its group.

About the account, the hub knows its name and language, which computers are in it (by their hub
identifiers) and the identifiers of the paired devices (random numbers each computer picks, not
derived from their names or keys), to end their sessions when they are removed. It also sees when
each device uses its session, from which IP and with which language. It does not know what the
computers or the devices are called, nor anything about the sessions. The web app signs in to the
account with a one-time grant it asks its nido for over the encrypted channel
(`POST /api/v1/hub/session`, below), which the hub exchanges for a cookie. Each nido gets the
name and language of its account from the hub and passes them on to its devices when they
connect: that way the mobile app knows the language without a cookie.

## Claude sessions working together (the nido MCP)

Each Claude that nido launches gets nido's MCP server (`nido mcp`), with these tools:

- `sessions`: the Claude sessions on every computer in your group, with their state and `since`
  (when it started, if it is running, or when it stopped).
- `send`: a message to another session. It arrives through a Claude Code
  [channel](https://code.claude.com/docs/en/channels), and the answer comes back the same way.
- `read`: what a session has said since it was last read, its state and its pending question.
- `open`, `answer` and `close`: open a new Claude session (a child) in a folder on any computer
  in the group, answer its questions and permission requests, and close it.
- `rename`: change a session's nido name (the one shown by `sessions`, the web app and the mobile
  app), like `PATCH /api/v1/sessions/{id}`. Without `session`, it renames the calling session;
  otherwise, one it opened with `open`, on any computer in the group (a privileged session, any
  one but the other privileged ones). The name follows the usual rules: unique on its computer,
  and it can't be `nido`.
- `start` and `stop`: start a stopped Claude session on any computer in the group, picking up its
  conversation, and stop one (its conversation is kept). `stop` refuses a session that is working,
  has a pending question or has subagents or commands running in the background, unless asked with
  `force`; a session can't stop itself.
- `alert`: a notification to your phone (and a 🔔 in `nido ls` and in the apps), for when you
  asked to be told about something. It takes an optional `urgency`: `low` (something merely
  informative: it arrives silently), `normal` (the default) or `urgent` (only for a serious incident
  that needs you right away, or when you explicitly asked for an urgent alert; otherwise it stays
  normal). An urgent alert goes out at once, outside the
  limit of one notification every 30 seconds per session, with «⚠️» before its title; it rings
  even when you have paused notifications in the app and can break through Do Not Disturb or Focus
  if you allow it (on iOS it is *time-sensitive*; on Android it goes through the «Urgent»
  channel). At most one urgent alert per minute and session: the rest go as normal ones. The
  urgency travels inside the encrypted notification: the hub doesn't see it, and an older app
  treats every alert as normal.
- `secret`: asks you for a token or a password without it going through the conversation (see
  [Secrets, texts and files](#secrets-texts-and-files)).
- `clipboard`: a text for you to copy (a box with a Copy button in the web and the app), and a
  notification. Instead of `text`, it takes the `path` of a text file (relative to the session's
  folder, like `send_file`), so the content doesn't go through the conversation; for a command's
  output, the session runs `<command> | nido clip` (see
  [Secrets, texts and files](#secrets-texts-and-files)).
- `send_file`: a copy of a file to open or save from the web or the app, and a notification.
- `plan_set`, `plan_task`, `plan_get` and `plan_clear`: a plan of phases and tasks for the
  session's work, which you see live in the web and the app (a ring with the % in the session
  list, and a panel in the conversation). `plan_set` replaces the whole plan (`{title?, phases:
  [{id, name, tasks: [{id, name, status?, note?, by?}]}]}`); `plan_task` changes one task
  (`{id, status, note?, by?}`, where `""` removes the note or `by`). The statuses are `pending`,
  `in_progress`, `done`, `skipped`, `blocked` and `failed`; nido stamps `started` and `finished`.
  `by` says who does a task: another session (`machine/id`, which the web and the app link to) or
  a short text. `plan_get` returns the plan with its times (another session's, read-only, with
  `session`); `plan_clear` removes it. The plan is kept with the session (it survives restarts and
  `/clear`) and goes with `nido rm`. Ids are up to 64 letters, digits, `.`, `_` or `-`, unique in
  the plan; at most 50 phases and 500 tasks.
- `board`, `project`, `objective`, `join` and `leave`: the projects board of your hub account,
  which sessions can read and edit, and whose objectives they can join (see
  [The projects board](#the-projects-board)).
- `subscribe`, `unsubscribe` and `subscriptions`: a session asks nido to tell it when something
  happens to another one (on any computer in the group), so it doesn't depend on the other one
  remembering to tell it: `turn_done` (it was working and finished: with the start of its last
  message), `question` (it waits for an answer, a permission or a plan approval: with the question and
  its options), `started`, `stopped` (with the reason, if nido knows it), `limit` (it stopped at the
  usage limit, or because its conversation belongs to another account: then nido resumes it by
  itself with the active account, and there is no need to send it anything again, except in a
  utebo/ia session) and `subagent_done` (one of its
  subagents finished, in the foreground or the background). Without `persistent`, only the next event
  is told; with `persistent: true`, until it unsubscribes or either session is deleted. The notice
  arrives through the channel as a message from nido (`from_id="nido"`, with `event`, `session` and
  `session_name`), or waits in the inbox if the session is stopped. The subscriptions are kept on the
  computer of the watched session (in `<data>/subscriptions.json`), at most 50 per subscribed session
  on each computer.
- `wait_quota`: a session that is about to stop because its Claude usage is running out says so
  first (with an optional `note`), and nido wakes it once when the active account of its
  computer has usage again (below the automatic switch's threshold) and also: nido or you switch
  to another account, the window that was the most used when it called (5 h, weekly or a model's)
  resets and a new measurement shows it, or the measured usage drops at least 10 points from
  then. Not with the same usage: a session that stopped at 95% isn't woken just to stop again.
  The wake-up is a message from nido through the channel (`event="quota_available"`, with the
  note and the account's alias or number, never its email) or, without a channel, the same typed
  «continúa» nido uses after switching accounts (only with an empty input box and Claude not
  working). It is forgotten if the session is deleted, if you write to it directly, if nido resumes it
  after it stopped because its conversation belonged to another account, or if it finishes a turn of its own work (a background task finished) while the account has usage and
  without stopping at the limit; a message from another session, a nido notice or answering a
  question don't count. After an account switch, a session stopped at the limit is resumed by the
  switch itself, not by this (if it isn't within 2 minutes, this wakes it). One per session, in `<data>/quota_waits.json`; it doesn't apply to
  sessions with another Claude configuration, nor to utebo/ia ones.

What nido changes in your Claude setup:

- Every time `nido serve` starts, it registers the server in Claude's user configuration
  (`claude mcp add -s user nido -- <path to nido> mcp`), in `~/.claude` and in each profile
  directory (`CLAUDE_CONFIG_DIR`) your sessions use. If it is already there it is left alone; if
  it points to another `nido`, it is replaced.
- The Claude sessions it launches get `--dangerously-load-development-channels server:nido`
  (channels are a research preview, and nido's is a development channel) and
  `--allowedTools mcp__nido__sessions mcp__nido__read mcp__nido__send mcp__nido__alert
  mcp__nido__secret mcp__nido__clipboard mcp__nido__send_file mcp__nido__plan_set
  mcp__nido__plan_task mcp__nido__plan_get mcp__nido__plan_clear mcp__nido__board
  mcp__nido__project mcp__nido__objective mcp__nido__join mcp__nido__leave mcp__nido__subscribe
  mcp__nido__unsubscribe mcp__nido__subscriptions mcp__nido__wait_quota`. When it loads a
  development channel, Claude shows a warning at startup: nido accepts it for you, but only when
  the list is exactly `server:nido`.
- Only those twenty tools run without asking: they look, talk, or ask and send things to you
  (`secret` is controlled by its own dialog), keep the session's own plan, ask to be told about
  other sessions or woken when there is usage again, or work on the account's projects board. The board tools create and change what your other computers, the web app and the
  phone app see, without asking: a change can be undone by hand, but there is no history, and a
  tricked session could empty descriptions and notes, rename or archive. They don't touch any
  session. `board_delete` (deleting from the board, cascading; a deletion can't be undone, and there
  is no trash) is not on the list, and neither are `open`, `answer`, `close`, `rename`, `start` and
  `stop`, which act on other sessions: they go through Claude's usual permission prompt (in auto
  mode, its classifier decides).
- They also get `--disallowedTools "Read(//<state>/secrets/**)" "Edit(//<state>/secrets/**)"`,
  with the absolute path of nido's secrets folder (and its real path too, if there is a link on
  the way). Claude applies the `Read` rule to its Read tool and to `cat`, `head`, `<`… in Bash,
  and the `Edit` rule to Edit and Write: that way Claude doesn't read a secret into the
  conversation by mistake.
- The channel flags are only added if your Claude Code knows them. With an older one, the
  session starts without them and `sessions` shows a `channel_error`.

**Team and Enterprise plans**: an Owner has to enable channels for the organization
(*Organization settings → Claude Code → Channels*, or `channelsEnabled` in managed settings).
Until then the tools work but messages don't arrive: nido reads Claude's warning and `sessions`
shows `channel_error: "blocked by org policy"` for that session.

**Background sessions**: if Claude Code moves a session to the background, nido follows
the job's conversation (chat, search, `read`, state); while it stays there it doesn't receive
messages (`channel_error: "claude moved to the background"`), and stopping or restarting it stops
the job first (`claude stop`) and resumes its conversation.

### Secrets, texts and files

When a session calls `secret`, a dialog opens in the nido web and app with the secret's name and
the session's reason, and your phone gets a notification. What you type goes end-to-end encrypted
to that computer and is saved in a private file; the session gets the file's path, never the
value. You can have it remembered 2 hours, 7 days or forever, for every session on that computer
(never on other computers); otherwise it is only for that session. `secret` waits up to 15
minutes for your answer.

The session uses the secret in one of two ways:

- With its path, for programs that read it from a file (`--password-file <path>`).
- With `nido secrets run <name> --env VAR -- <command> [args…]`, for programs that want it in an
  environment variable: it runs the command with the secret in `VAR` and without showing it, and
  exits with the command's code. It takes the same one `secret` returned, so it only works inside
  a nido session (`NIDO_SESSION`). If `nido` is not in the session's `PATH`, `secret` also returns
  its full path: put it in double quotes, like the secret's path, because they may contain spaces.
  On Windows, `.cmd` and `.bat` commands (`npm`, `npx`…) go through `cmd /c`:
  `nido secrets run npm-token --env NPM_TOKEN -- cmd /c npm publish`.

If a program only takes the secret as an argument, Claude tells you so instead of using it.

To send you a text without writing it into the conversation, a session uses `clipboard` with a
file's `path`, or `nido clip`: `git diff | nido clip --title "the diff"` sends its standard input,
and `nido clip ~/.ssh/id_ed25519.pub` a file. It goes to the clipboard of the session it runs in
(`NIDO_SESSION`, so only inside a nido session), like `clipboard`: the web, the app and a
notification. It only answers how much it sent (`sent to the clipboard (1 KB)`), never the
content, in the terminal's language (`LC_ALL`, `LC_MESSAGES` or `LANG`: Spanish if it is `es…`,
English otherwise), unlike the rest of the command line, which is in Spanish. Only UTF-8 text, up to 64 KB: anything else is an error (for a binary file, use
`send_file`), and so is an empty text. Like `send_file`, it doesn't take anything from nido's
secrets folder.

Where they live and how long they last (`<state>` is `~/.local/state/nido`,
`$XDG_STATE_HOME/nido` or `$NIDO_HOME/state`; on Windows, `%USERPROFILE%\.local\state\nido`):

- Secrets, in `<state>/secrets/`, readable only by your user. A remembered one stays until it
  expires or you forget it; one that isn't remembered is deleted when its session is closed, or
  after 24 hours. A secret can be up to 16 KB.
- What `clipboard` and `send_file` send, in `<state>/outbox/`: kept 7 days or until the session
  is closed, at most the last 50 per session and 256 MB per computer (the oldest go first). A text
  can be up to 64 KB and a file up to 64 MB.
- On Windows nido doesn't change permissions: the files inherit those of your user profile, which
  are only yours. So the state folder must stay inside your profile (don't move it out with
  `XDG_STATE_HOME` or `NIDO_HOME`).

```sh
nido secrets                                      # the secrets remembered on this computer (never their value)
nido secrets forget <name>                        # forget one: the next session that needs it asks again
nido secrets run <name> --env VAR -- <command>    # run a command with a secret in VAR
<command> | nido clip [--title T]                 # send its output to the session's clipboard
nido clip <file> [--title T]                      # send a text file to the session's clipboard
```

If you set Claude Code's `MCP_TOOL_TIMEOUT` below 15 minutes, `secret` fails before you have time
to answer.

Security:

- The tools only reach the computers in your nido group, over the same end-to-end encrypted
  channel. Another computer in the group can't ask for secrets or send texts or files on behalf
  of a session: only the sessions on that computer can.
- Only a paired phone or browser (a person) can answer a secret, not the command line's token,
  which every session's `nido mcp` has. With no device paired, `secret` fails at once.
- The conversation doesn't see a secret as long as Claude doesn't read it, and nido makes Claude
  refuse to read it (see above). But a program that opens the file on its own can read it: this
  guards against accidents, not against a session that wants to read the secret.
- A session can only answer and close the sessions it opened with `open`, and rename itself or
  those.
- Each computer runs at most 10 sessions opened with `open` from the same computer (itself
  included), and keeps at most 50 of them registered.
- Trusting a folder is always up to you: `answer` refuses Claude's "trust this folder" question,
  and nido sends you an alert when a child is waiting on it (the session that opened it learns
  it from `read`). The session list says when Claude is waiting on it (`claude.trusting`),
  so the web and the app can show it and you can answer it there.
- Claude is told that messages from other sessions don't come from you.
- A tricked session (a message with instructions slipped in) can change the projects board,
  because those tools don't ask for permission; deleting from it, and opening, answering,
  closing, starting or stopping other sessions, still does.

```sh
nido mcp off     # the next Claude sessions start without nido's MCP (running ones stay as they are)
nido mcp on      # back on
nido alerts      # alerts from the sessions on every computer in the group that you haven't seen
```

`nido mcp off` doesn't remove the server from Claude's configuration. To undo that too:
`claude mcp remove -s user nido` (and, for each profile,
`CLAUDE_CONFIG_DIR=<profile> claude mcp remove -s user nido`).

### The projects board

Your hub account has a board of projects, shared by the computers in the group, the web app and
the phone app: projects, each with its objectives (in order, with a state and a note), and the
sessions working on each objective (links), with their plan's progress. Each project, objective or
link is a separate document on the hub, encrypted by the clients with a key of the group's keyring
(below): the hub only stores and hands out what it can't read. For each one it sees only a random
id, its version, which key encrypted it, its size and when it changed (and that it was deleted),
but neither its type nor its content. It can't read the board, but it could hand out an older
version of an object, or not hand it out at all. A nido that uses no hub has no board.

The tools (they run without asking, except `board_delete`; see above):

- `board`: the board as compact text: each project with its objectives, their state and note, the
  sessions working on each one with their plan's progress, and the plan totals. With `archived`,
  the archived projects show too; with `project`, only that project, with its descriptions. If the
  hub can't be reached, it shows this computer's copy and says so.
- `project`: creates a project (`name`; `state` is `active` by default) or changes it (`id` and
  the fields to change: `name`, `desc`, `state`, which is `active` or `archived`). Project names
  are unique.
- `objective`: creates an objective in a `project` (`name`; `state` is `pending`; at the end
  unless `order` is given) or changes it (`id` and the fields: `name`, `desc`, `state`, `note`,
  `order`). The states are `pending`, `doing`, `blocked`, `done` and `dropped`. `order` is a
  real number: to put an objective between two others, the average of their `order`s. Names are
  unique within a project.
- `join`: links the calling session to an objective, so that it shows there with its plan's
  progress. If it already is, nothing changes; if its link was closed, it is opened again.
- `leave`: takes the calling session off an objective: it deletes its link (it doesn't close it).
- `board_delete`: deletes a project (`kind: "project"` and its `id`) together with its objectives
  and their links, or an objective (`kind: "objective"`, its `id` and, optionally, its
  `project`) with its links. It asks for permission: it can't be undone. Before nido 0.10.1,
  `delete` on `project` and `objective` deleted without asking; now it gives an error that says
  to use `board_delete`.

A project or an objective is named by its id, by its first 8 or more hex digits (`board` shows
them as `#1a2b3c4d`; the `#` is optional) or by its exact name, ignoring case. An objective by
name is looked for in `project` if given, otherwise in every project. A name or a prefix that
matches several gives an error with the candidates. Every change records who made it as
`<computer>/<session>`. Like the rest of the tools, they answer in English (Claude reads them).
What can't be read (without its key, or of a type this nido doesn't know) is listed by its id,
and is never changed or deleted.

Each computer copies the plan summary of its sessions (title, and how many tasks are done, in
total, active, blocked and failed) to their links: at most once every 30 seconds per session, and
only when it changed (`copied` says when). A stopped session keeps its links open. When a session
is removed, its links are closed (`closed`) with its last summary, and a closed link is deleted
after 30 days. A computer only touches its own sessions' links, and not even those it can't read
or whose objective it can't find: the objective may not have reached it yet, or the board may be
being uploaded again, and deleting the links then would lose them for good. An objective's links
are deleted with it, whoever deletes it (a session, the web app or the phone app). If some are
left anyway (an objective deleted from elsewhere, or a deletion cut halfway), each computer
deletes its own as soon as it sees that their objective was really deleted (its copy has a
tombstone, not just nothing). If the tombstone is no longer in the copy (the hub lost its board,
the copy was rebuilt from 0, or the tombstone expired on the hub before this computer saw it),
the link stays: without a tombstone there's no telling whether the objective will come back. If a
computer gets a new identity on the hub, its old links stay as they are: they are no longer its
own, and only go away with their objective (they aren't cleaned up as orphans either).

**Careful with the session registry**: nido closes the links of every session of this computer
that isn't in its registry (`sessions.json` in the data folder, below). If that file is lost, it
closes every link of this computer. Nothing opens them again by itself: the sessions have to
`join` again, and the closed links are deleted after 30 days. Don't start nido with another data
folder either (for instance by changing `XDG_DATA_HOME` in a service): besides the registry, it
holds the group (`group.json`, with the board's keyring) and the copy of the board, so nido would
start without the group or the keyring, unable to read the board. If nido can't understand
`group.json`, it sets it aside as `group.json.bad-<ms>` and starts without a group: that file
holds the board's keys, so delete it once you no longer need it.

Each nido keeps a copy of the board in `board.json`, in its data folder (`~/.local/share/nido`,
`$XDG_DATA_HOME/nido` or `$NIDO_HOME/data`; on Windows, `%USERPROFILE%\.local\share\nido`),
encrypted as the hub gives it. If the hub has no board at all (two full reads, a minute apart,
without a single object or deletion) and the copy has something, nido uploads its copy again, with
the current key, one object at a time (about 20 per minute); if another computer of the account
got there first, that computer's version stays. That brings the board back when a hub without
MongoDB restarts, and when a group of two computers is split: the hub may leave the account with
the removed one, and the one that stays starts with a new, empty account, to which it uploads its
copy.

The keyring belongs to the group (it syncs with the rest of the group, end-to-end encrypted), and
the web app and the phone app ask their nido for it (`GET /api/v1/board/keys`, in
[The API](#the-api)). The first key is made when it is first needed. The key changes whenever a
computer or a device is removed from the group (also with every "Sign out" of the web app, which
removes that browser), so that whoever left can't read what is encrypted from then on. The old one
is retired, and nido re-encrypts with the current key only the objects still encrypted with a
retired one, slowly (about 10 per minute among all the computers). A retired key is kept at least
30 days, and as long as some object uses it: that way a device with the old keyring that writes
with it while the computers are off doesn't leave anything unreadable. nido warns in its log (the
journal with systemd, `~/Library/Logs/nido.log` with launchd, `~\.local\state\nido\serve.log` on
Windows) above 16 keys; above 64 it removes early, with a warning, the oldest retired keys that no
object uses. A key that still encrypts something is never removed. A computer removed from the
group empties its keyring and its copy of the board.

## The API

It only answers on this computer (`127.0.0.1`), with `Authorization: Bearer <token>`: the one in
`~/.config/nido/token` (the command line) or a paired device's (which arrives over the encrypted
channel). From outside this computer only the encrypted channel answers (`/api/v1/e2e`). Messages
come in English, or in Spanish if the request asks for it with `Accept-Language: es`.

`DELETE /api/v1/phones/me`: the paired phone or browser that calls it signs itself out of every
computer in the group (the web app's "Sign out").

`POST /api/v1/voice/token`: a short-lived token for voice calls, so the web app or the phone app
can talk to the sessions with a live voice model. nido asks its hub for it and returns what the
hub gives: `{"token", "expires", "project", "location", "host", "model"}`, where `expires` is the
number of seconds the token has left. The audio goes straight from the browser or the app to the
voice model's provider (Google's Gemini Live): it goes through neither nido nor the hub, which
only hands out the token. Only a paired phone or browser can ask for it (`403` with the token in
`~/.config/nido/token`). Errors: `503` if nido is not connected to a hub (or the connection drops
while asking), `501` if the hub does not offer voice (an older hub that doesn't answer counts as
that, after 30 seconds), `429` if this computer reached the hub's voice limit, `502` for any
other error from the hub. An older nido, without this endpoint, answers `404`.

`POST /api/v1/hub/session`: a one-time grant for the web app to sign in to this computer's account
on the hub (see [The hub account](#the-hub-account)), which it exchanges there for its cookie.
nido asks the hub for it on behalf of the calling device and returns what the hub gives:
`{"grant", "expires"}`. Only a paired phone or browser can ask for it (`403` with the token in
`~/.config/nido/token`). Errors: `503` if nido is not connected to a hub, `501` if the hub does
not offer sessions (an older hub that doesn't answer counts as that, after 30 seconds), `429` if
this computer reached the hub's session limit, `502` for any other error from the hub. An older
nido, without this endpoint, answers `404`.

`GET /api/v1/board/keys`: the keyring of the projects board, which the web app and the phone app
use to encrypt and decrypt the board themselves: `{"current": "<kid>", "keys": [{"kid", "key",
"retired"}]}`, where `key` is the 32-byte key in standard base64 (with padding) and `current` is the
`kid` to encrypt with. It lists every key that still has its secret, sorted by `kid`: the active
one and the retired ones (`"retired": true`), which are still needed to read what was encrypted
with them. There are usually few (nido warns above 16, and above 64 it removes early the oldest
retired ones that encrypt nothing), but there is no fixed maximum: a retired key that still
encrypts something is not removed. If there is no active key yet, nido makes one and saves it
before answering. Only a paired phone or browser that the group still knows can ask for it
(`403` with the token in `~/.config/nido/token`, or for a device removed from the group, even from
another computer; `401` with a token that belongs to no one). Errors: `503` if something could
not be saved (the new key, or which keys this device has), and no key is given; try again. The
answer carries `Cache-Control: no-store`.

The hub account, `{"name", "lang"}` (either can be `null` until the account is first opened),
comes in `GET /api/v1/info` (`"account"`, or `null` if the hub hasn't told it yet), in the
information a device gets when it pairs or connects (`"account"`, or nothing) and in every list
from `/api/v1/events` (`"account"`, or `null`), which is sent again when it changes.

The voice memory, so that a call can pick up from earlier ones: the notes the voice agent takes when
you ask it to remember something (up to 50, of up to 300 characters each; a longer note is cut), the
summary of each of the last 20 calls (or, if the summary didn't arrive, a log of what was said and
done, up to 4000 characters; a longer text keeps its end, starting at a whole line). It doesn't keep
the handle to resume a conversation with the voice model: that is the hub's. It is kept in
`<state>/voice-memory.json` (`<state>` as in "Secrets, texts and files": usually
`~/.local/state/nido`), readable only by your user. Every computer in the group keeps a copy: each
change goes to the others over the end-to-end channel between nidos (through the hub, which can't
read it), and they are merged again when nido connects, when a computer joins the group and every
5 minutes, so the voice agent has the same memory whichever computer it talks to, even with one of
them down. Notes are merged by id (deleting one leaves a 30-day tombstone so it doesn't come back
from a computer that hadn't heard yet), calls by id (a summary wins over a log; otherwise the newest),
and the result keeps the newest 100 notes (so two full computers lose none; with more than 50, no
new note can be taken until some are forgotten) and the newest 20 calls. New note ids are random,
up to nine digits, so two computers don't repeat one; the notes of an older nido (counted from 1 on
each computer) get new ids of that kind when read. An older nido in the group neither sends nor
receives the copy. Going back to an older nido and then up again can duplicate notes: the older one
saves the file without its version, so on the way back the newer notes get new ids too, while the
other computers keep the old ones (forget the duplicates like any other note). Only a paired phone or browser can read or change it (`403` with the token in
`~/.config/nido/token`). To wipe it on every computer of the group, use
`DELETE /api/v1/voice/memory` (below) or, from the console, `nido voice forget-all`: it is forgotten
here at once and on the others when they merge (within 5 minutes), including what a computer that
hadn't heard yet brings back later; what is noted after that stays. Deleting the file no longer
wipes it: another computer that still has it gives it back.

- `GET /api/v1/voice/memory` → `{"notes": [{"id", "text", "at"}], "calls": [{"id", "at",
  "kind": "resumen" | "bitácora", "text"}]}` (`at` in ms since 1970).
  `DELETE /api/v1/voice/memory` → `204`: forgets all of it, on every computer of the group.
- `POST /api/v1/voice/memory/notes` `{"text"}` → `{"id"}`; `409` if there are already 50 notes.
  `DELETE /api/v1/voice/memory/notes/{id}` → `204`, or `404` if there is no such note.
- `POST /api/v1/voice/memory/calls` `{"id", "kind", "text"}` → `204`: saves the summary
  (`"resumen"`) or the log (`"bitácora"`) of call `id`, replacing the one with that id (a log
  never replaces a summary).

Invalid input (an empty text, an unknown `kind`, a bad call id) is a `400`, a body over 64 KiB is
a `413` (plain text, from the web server), and a memory file nido can't read or write is a `500`.
When reading it, a file nido doesn't understand (say, a bad hand edit) is set aside as
`voice-memory.json.bad` (or `voice-memory.json.bad.<ms>` if that one is already there) and the
memory starts empty; if it can't be set aside, that is a `500` too, so nothing overwrites it. An
older nido answers `404`.

`POST /api/v1/voice/consultas` → `{"cwd": "<absolute path>"}`: the empty folder where the voice
agent's Claude session for general questions works, so that it doesn't read what is in your home
folder (in manual mode Claude reads the files in its folder without asking, and what it reads
goes back to the voice model). It is always `<state>/consultas`, created if missing and readable
only by your user (`0700`); the request can't choose another one, and nido puts nothing in it.
Like the memory, only a paired phone or browser can ask for it (`403` with the token in
`~/.config/nido/token`). If something that isn't a folder is already at that path (a file, or a
link, even one to a folder), or the folder can't be created, it answers `500` and leaves what is
there untouched. An older nido answers `404`.

A Claude session whose folder is that one (whatever its name; a session called "consultas"
elsewhere is like any other) runs apart from your own Claude configuration, every time nido starts
or resumes it: without your user settings (`--setting-sources project,local`: no extra folders, no
default mode, permissions, hooks or plugins of yours), in manual mode (`--permission-mode
default`) and without MCP servers (`--strict-mcp-config`), not even nido's (it can't message, read
or start other sessions; nido doesn't need it there). Your login isn't in those settings and
keeps working, unless it depends on them (an `apiKeyHelper`, or a key in their `env`).

`POST /api/v1/pair` (body `{"days": 30}` optional, for a reusable code) creates a pairing code and
returns `{"uri": "nido://pair?…", "expires", "reusable", "direct",
"hub"}`. When nido is connected to the hub it also returns `link`, the hub's web app with the code
after the `#`: `<hub>/app#nido=<uri encoded like encodeURIComponent>` (e.g.
`https://hub.example.org/app#nido=nido%3A%2F%2Fpair%3F…`); without a hub there is no `link`.
`DELETE /api/v1/pair` revokes the reusable code.

Each Claude session in `GET /api/v1/sessions` has, in `claude`, `model` (the display name of the
model of Claude's last reply, e.g. `"Opus 5.5"`, or the one nido last set; `null` if unknown) and
`models` (the models that can be chosen, as Claude's `/model` menu showed them the last time nido
opened it, without `Default`; until then `["Opus", "Fable", "Sonnet", "Haiku"]`, which also work
as requests). `GET /api/v1/info` has `models` too. Each `screen` message of
`/api/v1/sessions/{id}/live` has `mode`, the permission mode Claude's footer shows: `"auto"`,
`"manual"`, `"acceptEdits"`, `"plan"`, `"bypassPermissions"` or `null` (not shown or not
understood, e.g. while a menu is open).

The `menu` of each `screen` message of `/api/v1/sessions/{id}/live` (what Claude asks on screen,
answered with `POST /api/v1/sessions/{id}/answer`) has `context` when Claude asks for permission
(`"kind": "permission"`): what its dialog shows above "Do you want to proceed?", so that one knows
what one approves: the tool (`Bash command`), what it does, the command and Claude's warnings, one
string with the lines as the terminal wrapped them, without their common indentation, without
"Tip:" lines, at most 120 lines (then `…`). It is absent in other menus.

`POST /api/v1/sessions/{id}/answer` with `{"message": "…"}` sends a message to Claude as if typed
in its input box: it pastes the text (as a bracketed paste, so several lines don't go one by one)
and presses Enter. Control characters other than newlines and tabs are removed first, so the text
can neither end the paste nor turn into keystrokes (Esc, shift+tab, ctrl+c…); `409` if nothing but
control characters is left. While a menu, a question, a permission request or an MCP server's form
is on screen it sends nothing and answers `409` ("Claude is waiting for an answer in a menu: answer
it first"): the text and the Enter would go to the menu. It checks the screen again right before
each Enter: if a menu showed up after the paste, it does not press it, the text stays in the input
box and it answers that same `409`. Answer the menu first (`option`, `questions`, or `option` "No"
plus `text` to tell Claude what to do instead; if another menu shows up before that text is sent,
the option is still chosen and nido answers `409` "the option was chosen, but Claude is waiting
in another menu: the text was not sent").

An answer with `option` or `questions` can carry `expect`, what the client confirmed with the user,
so that nothing else gets answered if the screen changed in between:

```json
{"option": "Yes", "expect": {"kind": "permission", "context": "Bash command\n\n  rm -rf build"}}
```

- `kind`: the `kind` of the menu as the `menu` of `/live` gives it: `"question"`, `"review"`,
  `"permission"`, `"plan"`, `"limit"` or `"menu"` (anything else matches no menu).
- `context` (optional, only checked with `option`): the menu's `context` as it was shown.
  It is compared after normalizing both sides like the web app does: each warning block (from a
  line starting with `⚠` up to the next blank line) becomes one line without digits and with its
  whitespace collapsed, since Claude's countdown changes every second; every other line must be
  the same. An already normalized `context` works too. `""` means the menu had no `context`, and
  only matches a menu that still has none; leaving `context` out (or `null`) means it is not
  checked.

nido reads the screen once and checks it right before pressing the keys (a window of a few
milliseconds remains between that read and the keys reaching Claude). It answers `409` ("what was
confirmed is no longer on screen") without pressing anything if there is no menu, its `kind` is
another, or `context` is given and differs. With `questions` only `kind` is checked (each question
is checked by its text anyway). With `expect`, `option` must be one of the labels, whole (the
label plus the line below it if the terminal wrapped it): neither the beginning of one nor an
option number (`"Yes"` never picks "Yes, and don't ask again…", nor "Yes, and use auto mode" in
a plan). `expect` together with `message`, `suggestion` or `form` is rejected with `400` ("expect
only works with option or questions"): those don't answer a menu, so there is nothing to check
it against. Without `expect` nothing changes. An older nido ignores `expect`.

In a question whose options have previews (the box Claude draws to the right of the options), each
option of that `menu` has `preview`: its preview text, as given to AskUserQuestion in the
transcript (the screen only shows the one of the option under the cursor; that one is used if the
transcript does not have it). Options without a preview have no `preview`.

`POST /api/v1/sessions/{id}/mode` `{"mode": "plan"}` changes Claude's permission mode by pressing
shift+tab and reading the footer after each press, until it shows the mode asked for; it works
while Claude is working too, and on the way it may briefly go through other modes. Returns
`{"ok": true, "mode": "plan"}`; `400` for an unknown mode; `409` if it could not (the session is
not running, a menu or a question is on screen, the footer is not understood, the mode is not
reachable with shift+tab, or Claude is working in plan mode, where shift+tab could approve its
plan; just passing through plan mode on the way is fine).

`POST /api/v1/sessions/{id}/model` `{"model": "Opus 5.5"}` changes Claude's model for this
session only: with Claude idle, no menu on screen and nothing typed in its input box, it types
`/model`, moves the menu's cursor to that model with the arrow keys (never `Default`) and presses
`s` ("use this session only"); it never presses Enter in that menu, which would make it the
default for new sessions. A model, a label (`"Sonnet"`) or its beginning (`"Opus"`: the first
option that starts like that) can be asked for. Returns `{"ok": true, "model": "Opus 5.5"}`, with
the model as the menu shows it; `400` without a model; `409` if it could not (Claude working, a
menu or a draft on screen, the option not in the menu, no "session only" in the menu…), after
closing the menu with Esc if it was open.

What is sent to Claude while it works waits in its queue (in the terminal, above its input box,
with "ctrl+x ctrl+s to send now"). Each `screen` message of `/api/v1/sessions/{id}/live` has
`queued`: the queued messages, oldest first, as Claude Code wrote them in the current transcript
(e.g. `["first message", "second\nwith two lines"]`), without its own notices (background task
notifications); always present, `[]` when there are none. It is `[]` whenever Claude's screen
does not show the queue, whatever the transcript says.

`POST /api/v1/sessions/{id}/queue/send` sends the queued messages to Claude right away, without
waiting for it to finish what it is doing, by pressing ctrl+x ctrl+s, and waits until the queue
is gone from the screen. Returns `{"ok": true}`; `409` if it could not (the session is not
running, there is no queue on screen, a menu or a question is on screen, or the queue did not go
away).

`POST /api/v1/sessions/{id}/queue/edit` takes the queued messages back to edit them: with Claude's
input box empty and the queue on screen, it presses ↑ (Claude moves every queued message into its
input box, one per line, and empties the queue) and deletes that text from the box with
backspace. Returns `{"ok": true, "text": "first message\nsecond\nwith two lines"}`: the messages
joined with newlines, as the transcript recorded them. `409` if it could not (the session is not
running, there is no queue on screen, a menu or a question is on screen, something is typed in
Claude's input box, or ↑ did not move the queue to the box); if the box could not be emptied
afterwards, `409` too, and the text stays in Claude's input box (visible in the terminal).

What sessions send with `clipboard` and `send_file`: `GET /api/v1/sessions/{id}/items` lists
them, oldest first (`{"items": [{"id", "kind": "clipboard" | "file", "title", "name", "size",
"at", "expired"}, …]}`, expired ones included), and `GET /api/v1/sessions/{id}/items/{item}`
returns the text or the file, always as an attachment (`410` if it expired, `404` if there is no
such item). `DELETE /api/v1/sessions/{id}/items/{item}` dismisses one (the web's and the app's ✕)
for every device: its copy is deleted and it leaves the list, expired or not, along with its
unread notification. Returns `{"ok": true}`; `404` if the session or the item doesn't exist (or it
was already dismissed). Each session in `GET /api/v1/sessions` has `items_rev`, which changes
whenever its items do (one sent, expired or dismissed; absent until they change after nido
starts): when it changes, ask for the list again.

The plan a session keeps with the `plan_*` tools: each session in `GET /api/v1/sessions` (and in
`/api/v1/events`) that has one carries `plan: {title?, done, total, active, blocked, failed,
current?, rev}` (`done` counts `done` and `skipped`; `current` is the name of the first task
`in_progress`; `rev` changes with every change, and never repeats across restarts). `GET
/api/v1/sessions/{id}/plan` returns the whole plan: `{title?, phases: [{id, name, tasks: [{id,
name, status, note?, by?, started?, finished?}]}], updated}`, with times in milliseconds since
1970; `404` if the session has no plan. When `rev` changes, ask for it again.

Messages other sessions sent with `send`, and nido's own notices (from subscriptions and
`wait_quota`), that are still waiting in a session's inbox (queued while it is stopped or
starting, or handed to its Claude but not yet seen in its conversation): each session in `GET
/api/v1/sessions` (and in `/api/v1/events`) that has any carries `pending: <n>`; absent when there
are none. It changes as soon as a message or a notice is queued or delivered, or the session is
deleted. The web and the app show it next to a stopped session (the messages arrive when it
starts).

### Searching conversations

`GET /api/v1/search?q=<text>&limit=50` searches the current conversation of every Claude session
of this computer (the one the chat view shows; not the ones before a `/clear` or a restart). Only
what you wrote and what Claude answered, as text: not tool calls or their output, commands
(`/model`…), background task notices, subagents, Claude Code's internal messages, messages Claude
Code writes on Claude's behalf (usage limit, API errors, `<synthetic>`), nor the summary written
when the conversation is compacted.

- Case and accents don't count: both sides are lowercased and decomposed (NFD) without combining
  marks, so `codigo` finds `Código`.
- `q` is split on whitespace and every word must be in the message (AND); all of them are
  highlighted. `400` (`{"error": …}`) if `q`, trimmed, has fewer than 2 characters, or nothing is
  left to search after normalizing.
- `limit`: 50 by default, at most 200 (a bigger one counts as 200).

```json
{
  "sessions": ["3f9c1a2b"],
  "messages": [
    {
      "session": "3f9c1a2b",
      "sid": "8e1b…",
      "at": 1048576,
      "id": "5d2e…",
      "ts": 1794478830123,
      "role": "assistant",
      "text": "…the login code is in src/auth.rs, the function that checks the token…",
      "hits": [[5, 10], [11, 15]]
    }
  ],
  "truncated": false
}
```

- `sessions`: ids of the sessions whose name, folder or working directory contain every word
  (same normalization).
- `messages`: newest first (by `ts`, then by position), at most `limit`. `session` is the nido
  session, `sid` its Claude conversation (`claude.session_id`), `at` and `id` the message's `at`
  and `id` in the chat (see below: open it with `chat?around=<at>&sid=<sid>`), `ts` when it was
  written (ms since 1970; `0` if unknown), `role` `"user"` or `"assistant"`.
- `text`: about 160 characters of the message around its first match, with `…` where it was cut
  and line breaks as spaces. `hits`: where the words are in `text`, as `[start, end)` indexes in
  **Unicode characters (code points), not UTF-16 units nor bytes** (an emoji is one character;
  in JavaScript, index `[...text]`, not `text`). Sorted, with overlapping matches merged.
- `truncated`: some conversation has more text than nido keeps for searching (8 MB of text per
  conversation, the most recent), so its oldest messages were not searched.

The index lives in memory: it is built the first time something is searched (it reads the whole
transcripts, so it takes as long as reading them from disk) and afterwards only what is new in
each transcript is read, so later searches take milliseconds. It starts again if the session's
conversation changes or the transcript is rewritten.

### The chat around a message

`GET /api/v1/sessions/{id}/chat` (and the `chat` messages of `/api/v1/sessions/{id}/live`) give
every item an `at`: the byte offset where its line starts in the transcript. It identifies the
message (several items of one line, e.g. Claude's text and a tool call, share it) and it is what
search returns.

`GET /api/v1/sessions/{id}/chat?around=<at>&before=30&after=30&sid=<sid>` returns, instead of the
end of the conversation, up to `before` items before `at` and up to `after` items from `at` on, in
the same shape as without `around`, plus a few fields:

```json
{
  "session_id": "8e1b…",
  "items": [{"kind": "user", "id": "…", "at": 1040002, "ts": "…", "text": "…", "images": 0}, …],
  "results": [],
  "start": 1040002,
  "offset": 1061377,
  "more_before": true,
  "more_after": true,
  "truncated": true,
  "reset": false
}
```

- Windows are whole lines: a side may bring one or two items more than asked so that the items of
  a line are never split. Every tool call in the window comes with its result if the
  transcript already has it, even when the result's line is after the window (nido looks up to
  8 MB past it).
- `start`: where the first line of the window starts. **Older** items: `around=<start>&before=N&after=0`
  (only items before `start`).
- `offset`: just after the last line of the window. **Newer** items:
  `around=<offset>&before=0&after=N` (only items from `offset` on). `results` has the results that
  lines in the window bring for tool calls of earlier windows (`tool_id`, like `/live`).
- `more_before` / `more_after`: whether there are items before `start` / after `offset`.
  `truncated` is `more_before` and `reset` is `false`, so old clients read it like a first chunk.
- **Back to the end and live**: when `more_after` is `false`, nothing is missing after `offset`:
  connect `/live?sid=<session_id>&offset=<offset>` and new items and results arrive from there.
  Otherwise, open `/live` from the start as usual (`offset=0&limit=…`).
- `before` and `after` default to 30 and are capped at 1000; `0` is allowed (`before=0&after=0`
  only tells, with `more_*`, whether there is anything on each side).
- An `at` that is not where a line starts counts as the start of the next line; one past the end
  returns the last `before` items with `more_after: false`. If the session has no transcript yet,
  the window is empty.
- `sid`: the conversation `at` belongs to (`sid` in search results). `409` if it is no longer the
  session's current one (e.g. after a `/clear`): `at` would point somewhere else.
- Only the window is read (backwards from `at`), so it does not depend on the size of the
  transcript. The same goes for the first load without `around` (`offset=0` with `limit`, in
  `/chat` and `/live`): the last items are read backwards from the end.

## Install

There are binaries for Linux (x86_64 and ARM64), macOS (Apple Silicon and Intel) and Windows
(x86_64) in [Releases](https://github.com/jleal52/nido/releases). Each release includes
`SHA256SUMS` to verify them.

**Linux** (and WSL 2), with a systemd user service. Replace `x86_64` with `aarch64` on ARM:

```sh
curl -fsSL https://github.com/jleal52/nido/releases/latest/download/nido-x86_64-unknown-linux-gnu.tar.gz | tar -xz
cd nido-x86_64-unknown-linux-gnu
install -Dm755 nido ~/.local/bin/nido
install -Dm644 contrib/nido.service ~/.config/systemd/user/nido.service
systemctl --user daemon-reload && systemctl --user enable --now nido
```

**macOS**, with a launchd agent. Replace `aarch64` with `x86_64` on an Intel Mac:

```sh
curl -fsSL https://github.com/jleal52/nido/releases/latest/download/nido-aarch64-apple-darwin.tar.gz | tar -xz
cd nido-aarch64-apple-darwin
install -d ~/.local/bin ~/Library/LaunchAgents
install -m755 nido ~/.local/bin/nido
sed "s/USUARIO/$(whoami)/g" contrib/nido.plist > ~/Library/LaunchAgents/io.github.jleal52.nido.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/io.github.jleal52.nido.plist
```

The macOS binaries are signed with a Developer ID: macOS recognizes nido across updates and keeps
the privacy permissions you gave it (to Documents or Downloads, for instance), so sessions don't
get stuck waiting on that dialog again after each update. They are not notarized. Downloaded with
`curl`, as above, macOS lets it run; if you download it with a browser and macOS won't open it,
remove the download flag with `xattr -d com.apple.quarantine ~/.local/bin/nido`.

**Windows 10/11** (PowerShell), with a scheduled task that starts nido when you sign in, as your
user and with no window (`nidow.exe` launches it without a console):

```powershell
$zip = "$env:TEMP\nido.zip"
Invoke-WebRequest https://github.com/jleal52/nido/releases/latest/download/nido-x86_64-pc-windows-msvc.zip -OutFile $zip
Expand-Archive $zip -DestinationPath "$env:TEMP\nido" -Force
New-Item -ItemType Directory -Force ~\.local\bin | Out-Null
Copy-Item "$env:TEMP\nido\nido*.exe" ~\.local\bin\
~\.local\bin\nido.exe service install          # --name other-name: as shown in the web and mobile apps
```

For `nido` to work in any terminal, add `~/.local/bin` (on Windows, `%USERPROFILE%\.local\bin`)
to your `PATH` if it isn't there.

### Build it yourself

With Rust 1.88 or newer ([rustup](https://rustup.rs)):

```sh
git clone https://github.com/jleal52/nido && cd nido
cargo build --release      # produces target/release/nido (and on Windows, nidow.exe too)
```

and then the same steps as above with `target/release/nido` instead of the downloaded binary.

On Windows it listens on `127.0.0.1:7691` (7690 may belong to WSL on the same computer), the log
is in `~\.local\state\nido\serve.log` and `nido service uninstall` removes the task. Signing out
of Windows closes nido's sessions; when you sign in again, the autostart ones open.

To update it: Windows won't let you replace a running `.exe`, but it will let you rename it.
Rename `nido.exe` and `nidow.exe` (e.g. to `nido.old.exe`), copy the new ones and restart the task
(`schtasks /End /TN nido` and `schtasks /Run /TN nido`): the manager restarts and the sessions
keep running.

By default it listens on `127.0.0.1:7690`. For the phone to connect directly at home, add the LAN
address with `NIDO_BIND` in a unit *drop-in* (`~/.config/systemd/user/nido.service.d/bind.conf`):
only the encrypted channel is served on it.

Restarting the manager doesn't touch the sessions: each one is its own unit (`nido-s-<id>`, with
`MemoryMax=4G`).
