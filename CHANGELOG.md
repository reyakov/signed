# Changelog

## Unreleased

### Added

- Run Signed in a browser. `web/` builds the app to WebAssembly on GPUI's web platform and `web/www` serves it, with the nostr database in IndexedDB and the settings in local storage. Explore, issues, pull requests, profiles, the Inbox, Settings and signing in with a secret key or a NIP-07 extension work there. Clones, the Commits and Files tabs, the terminal and the `si` command stay in the desktop app. Build with `web/script/build-wasm.sh` and `npm run build` in `web/www`
- Add a `si` command line interface. `si desktop` opens the desktop app, and `si clone`, `si publish`, `si sync` and `si delete` manage repositories with the app's identity, data and keychain without the app running
- Add a `git-remote-nostr` git remote helper. Plain `git clone`, `fetch` and `push` work with `nostr://` URLs outside the app, and a push declares its state to the grasp server with the identity the desktop app stores
- Install the `si` command and the `git-remote-nostr` helper from the Command Line Tool row in Settings, which links the binaries built next to the app into `/usr/local/bin` or `~/.local/bin` on macOS and Linux and copies them into `%LOCALAPPDATA%\Microsoft\WindowsApps` on Windows, folders that must be on your PATH
- Add a confirmation dialog before deleting a repository
- Add a profile panel with a user's avatar, name and bio, their repositories with their last activity and their recent git activity. Open it with View profile in the user menu or by clicking the repository owner in a repository's header
- Send a system notification for every step of a commit sync started from the Sync button in the Commits list, with the result at the end, and show a failed sync's error in a Sync failed dialog
- Add a Download button to a commit's diff that saves the commit as a `.patch` file through a save dialog
- Browse a commit's files as of that commit from the Commits list. The short id on a row shows the commit's files in place of the worktree, and the header's commit chip and the branch selector show it until a branch or tag is picked again. A file missing from the commit shows File is not in this commit
- Add a searchable Repositories list to the titlebar for switching repositories, creating one and rescanning local repositories
- Resize split panels by dragging their divider, double-clicking it to restore the half split, or focusing it and pressing the arrow keys
- Switch between repositories with `secondary-1` to `secondary-9` and open the Create Repository dialog with `secondary-n` (cmd on macOS, ctrl on others)

### Changed

- Draw a small shadow around the panel frame in dark mode
- Replace the dockable workspace with a titlebar above one tabbed main panel. The titlebar holds the Explore button, the repository switcher, the main panel's tabs, the Create repository and Inbox buttons and the user menu. The sidebar and the other docks are gone
- Open Explore from a button in the titlebar. Explore is the first panel at launch and after signing in or out, which closes the open tabs
- Show the signed-out screen as a photo banner picked from three backgrounds, with a headline image and the Join now and Import identity buttons, in a 300 pixel sidebar beside the Explore list
- Draw the titlebar in the app. Drag it to move the window and double-click it to maximize. On Windows, and on Linux when the window has no system decorations, it carries the minimize, maximize and close buttons
- Use the operating system's window material behind the app, Mica on Windows 11 and a blurred backdrop on Windows 10, macOS, KDE on Wayland and Omarchy, and go opaque when reduce transparency is on
- Show the panel toolbar, with zoom and close buttons, on the commit diff, About, New issue, New pull request and Send patch split panels. Zoom fills the window with the panel and toggles back
- Show a commit's diff as one collapsible card per file, all collapsed by default, with the file tree hidden until toggled on. A toolbar above it shows the added and deleted line totals and the changed file count, with a Wrap switch and an Expand or Collapse button
- Show the commit's author, co-authors, date, full id and parents in the diff header, with copy buttons for each id
- Show a pull request's description, commits and changes in one scrollable main panel, and its discussion with a pinned comment form in the split pane
- Show the repository owner's avatar and the title in an issue's or a pull request's tab
- Show an issue's participants and labels in an Issue details split pane
- Show each pull request commit's id, title and changed line counts on one row
- Show who opened a pull request, when, and its target and source branches under the title
- Give the Commits and Discussions section headers an icon and a count badge
- Open the New issue form in a split panel instead of a dialog. It stays open until the issue is published and shows a failed publish in the form
- Open issue and pull request details in a new tab instead of the split panel
- Show each commit of the Commits list on one row with its author avatar and name, short id and summary
- Open a repository's About in a split pane instead of a dialog
- Open the Inbox from a bell button in the titlebar
- Show each clone command's text next to its copy button in the Code popover
- Publishing a local repository now also writes a `nak git` compatible `nip34.json` into it, kept out of the repository through `.git/info/exclude`
- Opening a repository no longer runs a forced checkout of its worktree
- Deleting a repository now waits until a relay accepts its deletion events
- Open menus, popovers and combobox dropdowns below their trigger, aligned to the edge nearer the window center, instead of at the pointer
- Wrap to the other end when arrowing past the first or last item of a menu, combobox or command palette
- Give Explore cards, issue and pull request rows, commits and repository switcher entries ids that follow their item instead of their position, so hover and focus stay put when a list refreshes or reorders
- Change the app, Flatpak and Snap identity to `build.signed.signed`, which `si desktop` opens on macOS and Windows uses for the taskbar and notifications
- Draw buttons, comboboxes, dropdown triggers and menu rows as pills, show loading as a spinning loader icon and use a stronger selection tint
- Draw dialogs on the window background and give the Settings dialog a fixed 600 pixel width
- Show a refresh error in the Inbox, a failed commit list load in the Commits panel and the Pull requests view's warnings and errors as inline alerts
- Keep the Explore list at its scroll position across background refreshes. A new search or filter still starts at the top
- Reuse the rendered file tree, commit diffs, README previews and split pane across repaints instead of rebuilding them every time, and lay out only the visible rows of the file tree and of long menus
- Truncate long tab and file tree labels, repository and author names with an ellipsis instead of letting them widen their row
- Build on Zed's `gpui` git revision instead of the published `gpui-pre` crates and GPUI Kit, and require Rust 1.100
- Clone a repository with its `refs/nostr/*` refs in one fetch instead of cloning and then fetching again
- Send one deletion request for a deleted repository's events instead of one per event
- Refresh a repository panel only for comments and statuses on the issues, patches and pull requests it holds, and fetch those statuses in one query
- Resolve checkout associations from the local repository scan instead of opening every scanned repository again
- Write a downloaded commit patch through `git show`, so it matches git's own output

### Fixed

- Fix the web app's interface freezing for about a second on every list refresh. Each refresh checked every event against every deletion request; the requests are now indexed by coordinate and author
- Fix the owner and updated label on an Explore card sitting higher than on the other cards when a repository's description is blank. A blank description now shows as No description, also in the repository's header
- Fix a long description in Settings pushing its control past the dialog's edge. The description now wraps inside the row
- Fix the panel frame's border being invisible in dark mode, where it matched the window backdrop
- Fix the status badge on issue and pull request rows sitting below the title. It now sits in a fixed-width column to the left of the title
- Fix opening a local repository or switching its branch discarding uncommitted changes. A checkout now refuses to overwrite uncommitted edits or untracked files and leaves the branch untouched when it fails
- Fix viewing a commit diff crashing when the repository configures an external diff driver
- Fix an unreadable `settings.json` being replaced by defaults on the next settings change. The file is now left untouched and the error is shown in Settings
- Fix the app panicking at startup when the nostr database or a platform directory cannot be opened. A damaged database now falls back to a temporary cache and says so in a system notification, and other startup failures quit cleanly
- Fix a pending session restore replacing an identity that was just imported, or signing back in after signing out
- Fix a stored credential that fails to read reporting nothing. The error is now shown and the app signs out
- Fix silent failures when publishing a new identity's relay list, profile or grasp server list, or removing the stored credential on sign-out. A toast now shows the error
- Fix the identity name limit counting bytes instead of characters. Names with multibyte characters now fit the 255 character limit
- Fix the app panicking when the signer's lock is poisoned. The last signer is kept
- Fix the New pull request panel closing as if the pull request was published when the patch or the pull request event failed to publish
- Fix a second click on Create issue or Update pull request publishing twice. The buttons now show a spinner and are disabled while publishing
- Fix push and clone actions staying blocked with "already in progress" after their view closed mid-operation
- Fix the Reset remote to local dialog reporting no deleted refs while a grasp server was unreachable. The reset is now blocked until every server can be listed
- Fix the Reset remote to local dialog closing before the reset finished. It now stays open with a spinner and shows the failure
- Fix the Initialize repository dialog showing nothing when its branches cannot be listed
- Fix removing a grasp server, scan path or publish dialog server deleting a different row after an earlier removal
- Fix exported commit patches turning a file without a trailing newline into one with a newline
- Fix each patch event of a multi-commit series repeating every later commit's patch, and series with CRLF line endings being split at the wrong offsets
- Fix mirror cache directories colliding for repository identifiers that differ only in characters removed by sanitization
- Fix profiles staying stuck after a failed database query, and a repository view showing "Cloning repository" forever when no announcement is found
- Fix a file preview or last-commit label from the previous branch appearing after a quick branch switch
- Fix commit patch downloads failing silently and dismissed pull request alerts staying on screen
- Fix the Issues and Pull requests lists panicking when the list shrinks during a redraw
- Fix a pane shrinking below its minimum width when the window is smaller than the other panes' minimums
- Fix typing with an input method panicking on a reversed or split character range
- Fix the composition underline staying under text after an input method composition ends
- Fix a toast hiding a later toast when an older toast's fade timer fires
- Fix a malformed hex color in a system theme panicking the theme parser
- Fix busy dialogs being dismissed by Escape or a backdrop click while their task was still running
- Fix Escape not closing a dialog while one of its text fields has focus. One press now closes it
- Fix Tab moving focus out of an open dialog to the controls behind it. Focus now stays inside
- Fix closing a menu, popover or dialog losing keyboard focus. It now returns to the button or field that opened it
- Fix clicking outside an open dropdown returning keyboard focus to its trigger. Focus now stays on the control that was clicked
- Fix text typed into a field under a panel appearing up to a quarter second late
- Fix an open dialog taking keyboard focus back from the command palette or a toast button on every repaint
- Fix opening a dialog that is already open stacking a second copy. It now replaces the open one
- Fix the remove button of a Settings or grasp server row carrying its hover state over to the next row after a removal
- Fix the hover and selection highlight of a menu row covering only part of the row
- Fix pressing the scrollbar under an open overlay dragging the content behind it. A covered track now ignores the press
- Fix an auto-hide scrollbar staying hidden when the pointer first reaches its track. It now appears without waiting for another repaint
- Fix the file tree's scrollbar sitting inset from the sidebar's right border. It now sits against the border
- Fix the selected filter in the Explore, Issues and Pull requests views highlighting only after the pointer crossed it. It now highlights as soon as the filter is drawn
- Fix the Commits list and its count badge lagging behind the header after a repository opened or after a Sync. They now follow the mirror once it has caught up with the servers
- Fix the Sync buttons, the repository menu and the Code button staying disabled or loading after a sync, republish, reset or download finished
- Fix a deleted comment or status still showing under an issue, patch or pull request when it was fetched by its root id
- Fix the New pull request folder picker reporting a failed branch listing as "The chosen folder is not a git repository". It now shows what went wrong

### Removed

- Remove the Hide Tab Navigation Buttons setting and the previous and next tab buttons
- Stop reading the `Signed Light` and `Signed Dark` theme names and the font size, corner radius, focus ring and shadow keys from `settings.json`
- Remove the step-by-step push checklist from the Create Repository and Initialize Repository dialogs, which now show only a loading state on their submit button
- Remove the Participants and Labels column from a pull request's discussion, the tip commit's copy button from its header and the Toggle file tree button from its changes
- Remove the added, modified or deleted letter from each file's header in a commit diff

## v0.2.0 - 2026/10/21

### Added

- Follow the operating system's native theme on macOS, Windows and Linux (KDE, GNOME), applying the OS colors, fonts, radii and accessibility preferences.
- Add an identity import dialog, importing an existing identity by pasting its `nsec` secret key (encrypted with a new passphrase), NIP-49 `ncryptsec` (unlocked with its passphrase), or `bunker://` NIP-46 URI
- Add a dropdown menu on the signed-in user button in the sidebar
- Add sign-out feature, confirmed by an alert dialog before deleting the stored session credential
- Add a quit action, bound to `secondary-q` (cmd on macOS, ctrl on others)
- Allow choosing the default branch when publishing a repository
- Detect when local commits are not on Nostr yet, showing an unsynced count badge on sidebar repository rows and a Sync now banner on the repository view
- Add a step-by-step push checklist while publishing and syncing a repository
- Add a `Reset remote to local` action that republishes the mirror and deletes grasp refs the mirror does not have

### Changed

- Use the built-in light/dark syntax highlighting palette instead of the Signed palette bundled in `signed.json` when the native theme is active
- Increase the default theme corner radii from 2 to 4 and large radii from 6 to 8
- Surface backend errors as error notifications in the workspace instead of silently dropping them
- Break ties in repository activity lists by event id, so same-second events order deterministically
- Restructure the backend around domain types: git operations behind a `Repo` type, the grasp push pipeline behind `GraspPush`, nostr connectivity behind `NostrBackend`, and shared helpers consolidated into `utils`
- Fetch the logged-in user's grasp list, code follows, followed repositories, contacts, profile metadata, mute list, and blossom servers via gossip at login instead of the bootstrap relays
- Connect to grasp relays and load the inbox only after the user's grasp list event arrives
- Refresh the checkouts store only when the checkouts settings change
- Restructure the core crate into focused modules for announcements, pull requests, git events, inbox, and upstream state
- Publish nostr events directly through the client with relay acceptance required, removing the grasp push helper and its per-server retry loop so failures surface immediately
- Poll the repository sync drift check every 180 seconds instead of 60
- Track sync status per view instead of globally
- Merge the `PixelAvatar` into the `Avatar` component. Seed user pixel avatars from the public key instead of the display name, so avatars stay stable when a user renames

### Fixed

- Fix the repository view refreshing its mirror from the network while a push is in progress, so the refresh no longer races the push
- Fix opening a repository failing with a `destination already exists` error when two loads raced to clone its mirror, clones are now serialized and later loads reuse the finished clone
- Fix a repository never opening again after an interrupted clone left an unusable mirror directory behind, which is now removed and re-cloned
- Fix signing in with a `bunker://` URI silently generating a new identity instead of erroring when its master key cannot be parsed
- Fix repository sync failing with `state event in purgatory ... doesn't match push` when grasp servers hold branches or tags the local repository lacks
- Fix sync failing with `could not fetch refs/tags/...^{}` on repositories with annotated tags, where the peel entries `git ls-remote` reports for annotated tags were mistaken for missing refs

### Removed

- Remove the light/dark theme pickers and the font size, corner radius, focus ring and shadow settings from the settings dialog; colors and geometry now come from the native theme
- Remove dead code: the unused `login`/`logout` family, the unwired `SyncProgress` pipeline, `merge_pull_request`, inbox mark-read/archive APIs and the wasm32-only code paths

## v0.2.0-alpha - 2026/09/27

### Added

- Show an avatar in each panel's tab, using the repository owner's profile picture when set and a pixel avatar otherwise
- Add a Tab Bar setting to hide the previous/next tab buttons, hidden by default
- Add an Event Fetching Strategy setting, fetching a repository's activity from its announced relays only (Curated) or from every maintainer's relays as well (Uncensored, the default)

### Changed

- Migrate the GPUI foundation to the published `gpui-pre` crates and GPUI Kit 0.6, off the zed and gpui-component git pins
- Use the pixel avatar as the single fallback for a missing picture, sized and rounded to match the other avatars
- Redesign the dock tab bar, using muted grey active tab, added close buttons, double-click to zoom, and removed panel toolbar
- Connect to bootstrap relays on demand instead of at startup
- Fetch profile metadata in batches of 100 authors, applying every requested profile in a single database query
- Prefetch the 500 most recent profiles at startup instead of 200

### Fixed

- Render every avatar at one consistent size, where a surrounding border had shrunk pictures by two pixels and the pixel avatar ignored an explicit size
- Date repositories from their repository state event, so the explore list and open repository views show the latest push instead of the announcement date
- Fix background tasks outliving their view, so a closed repository panel or pull request view stops fetching and publishing on its own

### Removed

- Remove cover note support, the kind-1624 GitWorkshop and `ngit` extension outside the NIP-34

## v0.1.0-alpha - 2026/09/14

Initial alpha release.

### Added

- Create and unlock a passphrase-protected Nostr identity
- Browse and search NIP-34 repositories with All, Popular and Recent filters
- Scan local Git repositories and detect their NIP-34 and GRASP bindings
- Create, publish, clone and open repositories
- Repository view with files, commit history, branches and tags
- Colour-coded commit diffs
- Issues and pull requests with discussions
- Send patches and push branches
- Inbox for repository activity
- Settings for appearance, theme, GRASP servers and repository scan paths
- Release and packaging infrastructure
