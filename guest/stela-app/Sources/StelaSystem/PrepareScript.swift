// The helper that downloads and prepares one update while nobody is logged in,
// and the scripts that start and stop it.
//
// `softwareupdate --download` prepares the update too. While somebody is logged
// in at the screen it also queues the install for the next logout; with nobody
// logged in it stops at the prepare (read in the tool's code in 26C62, and seen
// with 27.3.1). It looks for that once, before it downloads. So the
// work is done by a job of launchd's system domain, which outlives the logout.
// The job is made for one run: it is not in /Library/LaunchDaemons, so no start
// finds it, and it takes itself and its files away at its end. They lie below a
// folder that only root can write to; /private/var/run is open to a group.
//
// The owner's password reaches it through a pipe that only root reads. It is kept
// in the helper's memory until macOS's tool takes it from another pipe, as
// `--stdinpass` does (0x1000019bc in 26C62's tool: one line of `getchar`s).
import Foundation

public enum PrepareScript {
  static let job = "org.stela.Stela.prepare"
  static let run = PrepareRun.directory + "/run"
  /// Where the app writes the owner's password once the helper runs.
  public static let pipe = run + "/password"

  /// How long the helper waits, in seconds.
  struct Pace {
    /// For its first word: on a Mac that is busy after a login this takes long.
    var start = 60
    /// For its end after that. macOS kills it after 30 (`ExitTimeOut`).
    var end = 40
    /// The question for it comes after the preflight, so it is read and answered
    /// in this time.
    var password = 300
    var logout = 600
    /// Between the logout and the checks: the login window has to come up.
    var settle = 10
    /// Between two signs of life.
    var beat = 30
    /// For macOS's tool, all in all.
    var work = 21_600
    /// Between two looks at what it waits for.
    var tick = 1.0
  }

  /// What an administrator runs to start the helper; nil when a part of it is not
  /// in its form. Prints `started=1`, or `error=WHY`.
  public static func start(
    _ update: OfferedUpdate, id: String, user: String, build: String
  ) -> String? {
    start(update, id: id, user: user, build: build, pace: Pace())
  }

  static func start(
    _ update: OfferedUpdate, id: String, user: String, build: String, pace: Pace
  ) -> String? {
    guard PrepareRun.isIdentifier(id), AppleBuild.isPlain(build), isAccount(user) else { return nil }
    let quoted = AdministratorScript.shellQuoted
    let shared =
      """
      id=\(id)
      label=\(quoted(update.label))
      user=\(quoted(user))
      build=\(build)
      tick=\(pace.tick)
      wait_start=\(pace.start)
      wait_end=\(pace.end)

      """ + places + AdministratorScript.asked + queue + ownership + checks
    let helper =
      shared + word
      + """
      wait_password=\(pace.password)
      wait_logout=\(pace.logout)
      settle=\(pace.settle)
      beat=\(pace.beat)
      work=\(pace.work)

      """ + helper
    return shared + "helper=\(quoted(helper))\nplist=\(quoted(plist))\n" + starter
  }

  /// The checks of `start` for the user to run, before anything is asked: what
  /// would refuse the download then is told without a password and without the
  /// minutes the preflight takes. Prints `ready=1`, or `error=WHY`; nil when
  /// `build` is none.
  public static func early(build: String) -> String? {
    guard AppleBuild.isPlain(build) else { return nil }
    return "build=\(build)\n" + places + AdministratorScript.asked + queue + ownership + checks + #"""
      exec 2>&1
      # Root looks again; a log that only root can read is no reason to refuse here.
      [ -r "$install" ] || { echo ready=1; exit 0; }
      check_start || { echo "error=$bad"; exit 0; }
      echo ready=1
      exit 0

      """#
  }

  /// `script` of `start`, after the preflight's probe and in one with it, so for
  /// one password. The helper is started only when the probe came to its end, so
  /// its wait begins after that; the app reads what the probe found and then
  /// gives it the password, or tells it to end.
  public static func withPreflight(_ script: String) -> String {
    "echo \(begun)\n(\n\(AdministratorScript.probe)\n) && echo \(ended) || { echo \"error=the preflight did not finish\"; exit 0; }\n"
      + script
  }

  private static let begun = "preflight.begin=1"
  private static let ended = "preflight.end=1"

  /// What `withPreflight` printed: the probe's facts, none unless all of them are
  /// there, and what `start` said.
  public static func parts(_ output: String) -> (preflight: PreflightFacts?, said: String) {
    let lines = output.split(whereSeparator: \.isNewline).map(String.init)
    guard lines.first == begun, let end = lines.firstIndex(of: ended),
      lines.lastIndex(of: ended) == end
    else { return (nil, output) }
    return (
      PreflightFacts(probeOutput: lines[1..<end].joined(separator: "\n")),
      lines[(end + 1)...].joined(separator: "\n")
    )
  }

  private static let places = """
    job=\(job)
    run=\(run)
    db=\(PrepareRun.directory)

    """

  /// The short name of an account.
  static func isAccount(_ name: String) -> Bool {
    (1...255).contains(name.utf8.count) && !name.hasPrefix("-") && name != "root"
      && name.utf8.allSatisfy {
        (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0)
          || [45, 46, 95].contains($0)
      }
  }

  /// `is_queued`: 0 when macOS has queued an install that the next logout or
  /// restart starts, 1 when not, and 2 when its log does not tell.
  /// After 0 or 2, `when_free` prints when that is over: a queued install counts
  /// for a day and in all of the start it was in, and a log has to go back as far.
  ///
  /// macOS leaves the line of a queued install in its log when the install is
  /// done. So one that was carried out does not count: its list names one build,
  /// macOS has started since, its softwareupdated then logged the change from
  /// another build to this one, and this one runs. Whatever is missing of that,
  /// or can be read in two ways, leaves it queued. (As 26C62 and 26C91 log it.)
  /// The times are the log's: a clock that is set forward by more than a day in
  /// one start can hide an install that is still queued.
  static let queue = #"""
    install=/private/var/log/install.log
    boot=$(/usr/sbin/sysctl -n kern.boottime | /usr/bin/sed -n 's/^{ sec = \([0-9]*\),.*/\1/p')
    # How many installs were queued since this start of macOS, or in the last 24
    # hours if that is longer; "?" if the log cannot tell. A line without a
    # readable time counts. Then the time of the last one, or 0; after "?" the
    # time the log begins, if it says that.
    queued() {
      runs=$(/usr/bin/sw_vers -buildVersion 2>/dev/null)
      [ -n "$boot" ] && [ -r "$install" ] || { echo "?"; return; }
      since=$(($(/bin/date +%s) - 86400)); [ "$boot" -lt "$since" ] && since=$boot
      LC_ALL=C /usr/bin/awk -v since="$since" -v boot="$boot" -v runs="$runs" '
        function at(s,  y, m, d, z, o) {
          if (s !~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] [0-9][0-9]:[0-9][0-9]:[0-9][0-9][-+][0-9][0-9]/) return -1
          y = substr(s, 1, 4) + 0; m = substr(s, 6, 2) + 0; d = substr(s, 9, 2) + 0
          if (m < 3) { y--; m += 12 }
          z = 365 * y + int(y / 4) - int(y / 100) + int(y / 400) + int((153 * (m - 3) + 2) / 5) + d - 719469
          o = substr(s, 21, 2) * 3600; if (substr(s, 23, 2) ~ /^[0-9][0-9]$/) o += substr(s, 23, 2) * 60
          if (substr(s, 20, 1) == "-") o = -o
          return z * 86400 + substr(s, 12, 2) * 3600 + substr(s, 15, 2) * 60 + substr(s, 18, 2) - o
        }
        !first { t = at($0); if (t >= 0) first = t }
        # The list after a queued line: one entry in quotes, then a parenthesis.
        entry && /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] / { entry = 0 }
        entry && /^[ \t]*\)$/ { if (names == 1 && builds == 1) build[entry] = b; entry = 0 }
        # What is no such entry may be another update.
        entry && $0 !~ /^[ \t]*"SUMacControllerDescriptor:.*"$/ { names = 2 }
        entry {
          names += split($0, part, /SUMacControllerDescriptor:/) - 1
          k = split($0, part, /\\n  productBuildVersion: /) - 1
          if (k > 0) { builds += k; b = part[2]; sub(/\\n.*/, "", b); if (b !~ /^[0-9A-Za-z]+$/) builds = 2 }
        }
        /Queued descriptor up for postlogout apply/ {
          t = at($0)
          if (t < 0 || t >= since) { entry = ++all; when[all] = t; names = builds = 0; b = "" }
        }
        /Previous System Version : / && $4 ~ /^softwareupdated\[[0-9]+\]:$/ && $5 == "Previous" {
          t = at($0); from = to = $0
          sub(/, Current System Version : .*/, "", from); sub(/.*, Current System Version : /, "", to)
          if (from !~ /\([0-9A-Za-z]+\)$/ || to !~ /\([0-9A-Za-z]+\)$/) next
          sub(/.*\(/, "", from); sub(/\)$/, "", from); sub(/.*\(/, "", to); sub(/\)$/, "", to)
          if (to == from || to != runs) next
          for (i = 1; i <= all; i++) if (build[i] == to && when[i] >= 0 && when[i] <= t && when[i] < boot + 0) done[i] = 1
        }
        END {
          for (i = 1; i <= all; i++) if (!done[i]) { n++; if (when[i] < 0) odd = 1; if (when[i] > last) last = when[i] }
          if (!first) print "?"; else if (first > since && !n) print "?", first; else print n + 0, odd ? 0 : last + 0
        }' "$install"
    }
    is_queued() {
      n=$(queued); last=${n#* }; n=${n%% *}
      later=$(/usr/bin/grep -a "Updates queued for later: " "$install" 2>/dev/null | /usr/bin/tail -1)
      case "$n" in 0|"?") ;; *) return 0 ;; esac
      case "$later" in *"queued for later: []"*) ;; "") return 2 ;; *) return 0 ;; esac
      [ "$n" = 0 ] && return 1
      return 2
    }
    when_free() {
      case "$later" in
        *"queued for later: []"*) list= ;;
        "") list="its log says which updates it keeps for later" ;;
        *) list="its list of updates to install later is empty" ;;
      esac
      case "$n $last" in
        "0 "*) time= ;;
        *" 0"|"? ?") time="macOS has begun a new log, because this one lacks a time" ;;
        *) time="it is past $(/bin/date -r $((last + 86400)) '+%Y-%m-%d %H:%M')"
          [ "$boot" -gt "$last" ] || time="$time and this Mac has restarted since" ;;
      esac
      [ -z "$time" ] || [ -z "$list" ] || time="$time, and "
      echo "once $time$list"
    }

    """#

  /// `foreign` is 0 when an update is prepared, or half prepared, that this app's
  /// own download did not make. What it did make is in the file `download`
  /// (`OwnDownload`), apart from the helper's last word: most runs end before
  /// macOS's tool begins, and must not change whose the files are.
  ///
  /// After it `mine` is the time to begin with: now, or that of the download that
  /// left the files there, because macOS may go on in the same directory.
  private static let ownership = #"""
    updates=\#(UpdateFiles.volume)
    own() { printf '%s\n' "$note" | /usr/bin/sed -n "s/^$1=//p"; }
    foreign() {
      note=$(/bin/cat "$db/download" 2>/dev/null); nl=$'\n'
      from=$(own began); to=$(own seen); mine=$(/bin/date +%s)
      # As strict as the page: whole, and times that are numbers.
      [ "${note%%$nl*}" = v=1 ] && [ "${note##*$nl}" = whole=1 ] && [ "$(own build)" = "$build" ] || from=
      case "$from:$to" in :*|*:|0*|*:0*|*[!0-9:]*) from= ;; esac
      [ "${from:-0}" -le 2147483647 ] 2>/dev/null && [ "${to:-0}" -le 2147483647 ] 2>/dev/null || from=
      # One that was cut off left its last word up to a beat before its end.
      case "$(own ended)" in 1) ;; 0) [ -z "$from" ] || to=$((to + \#(OwnDownload.slack))) ;; *) from= ;; esac
      for each in "$updates"/softwareupdate.* "$updates"/SFR/softwareupdate.*; do
        [ -e "$each" ] || continue
        made=$(/usr/bin/stat -f %B "$each" 2>/dev/null)
        [ -n "$from" ] && [ "${made:-0}" -ge "$from" ] && [ "$made" -le "$to" ] || return 0
        mine=$from
      done
      return 1
    }

    """#

  /// `check` looks at everything that has to be as it should before macOS may
  /// download, and puts what is not into `bad`. `check_start` is for the time
  /// before the logout, and looks also at who is logged in.
  private static let checks = #"""
    settings=/Library/Preferences/com.apple.SoftwareUpdate
    managed="/Library/Managed Preferences"
    # Whether somebody is logged in at the screen, or that cannot be told.
    at_screen() {
      [ "$(/usr/bin/stat -f %Su /dev/console 2>/dev/null)" != root ] || /usr/bin/who | /usr/bin/grep -q " console "
    }
    setting() { /usr/bin/defaults read "$1" "$2" 2>/dev/null; }
    check_start() {
      # With fast user switching somebody is still there after the logout, and the
      # helper would wait for nothing.
      if [ "$(/usr/bin/who | /usr/bin/grep -c " console ")" -gt 1 ]; then
        bad="another user is logged in at the screen, too. Log that user out first: the download runs while nobody is logged in"; return 1
      fi
      check
    }
    check() {
      bad=$(asked) && { bad=${bad#error=}; return 1; }
      # It prepares into the same place, and restarts this Mac when it is done.
      if /bin/ps -axww -o comm= 2>/dev/null | /usr/bin/grep -qE '(^|/)(startosinstall|InstallAssistant[^/]*)$'; then
        bad="Apple's full installer for macOS is open. Let it finish, or quit it"; return 1
      fi
      ! foreign || { bad="macOS is preparing an update that this app did not start, or has prepared one"; return 1; }
      is_queued
      case $? in 1) ;; 0) bad="macOS queued an install in this start or in the last 24 hours. See in Software Update which one before you log out or restart. A download is possible $(when_free)"; return 1 ;;
        *) bad="macOS's log does not tell yet whether an install is queued. A download is possible $(when_free)"; return 1 ;; esac
      [ "$(/usr/bin/sw_vers -buildVersion)" = "$build" ] || { bad="another macOS runs than before"; return 1; }
      if /bin/ls "$managed/com.apple.SoftwareUpdate.plist" "$managed/"*/com.apple.SoftwareUpdate.plist 2>/dev/null | /usr/bin/grep -q .; then
        bad="Software Update is managed on this Mac"; return 1
      fi
      # Never saved counts as off here, and as on for the download: so does macOS.
      auto=$(setting "$settings" AutomaticallyInstallMacOSUpdates); old=$(setting /Library/Preferences/com.apple.commerce AutoUpdateRestartRequired)
      [ "${auto:-0}" = 0 ] && [ "${old:-0}" = 0 ] || { bad="Install macOS updates is on in System Settings, General, Software Update. Turn it off"; return 1; }
      [ "$(setting "$settings" AutomaticDownload)" = 0 ] || { bad="Download new updates when available is not off in System Settings, General, Software Update. Turn it off; if it shows off already, turn it on and off again"; return 1; }
      free=$(/bin/df -g /System/Volumes/Data 2>/dev/null | /usr/bin/awk 'NR==2{print $4}')
      [ "${free:-0}" -ge \#(Preflight.room) ] || { bad="only ${free:-?} GB are free, and \#(Preflight.room) are needed"; return 1; }
      bad=
    }

    """#

  /// `say PHASE WHY` leaves word: all of it or nothing, and read by anybody.
  /// `after` is the phase that counts once it is known that nothing is queued, and
  /// `over` is 1 when macOS's own agent may go on with the update by itself.
  private static let word = #"""
    session=$(/usr/sbin/sysctl -n kern.bootsessionuuid)
    umask 077
    percent=; after=; over=0
    say() {
      why=$(printf %s "${2:-}" | LC_ALL=C /usr/bin/tr -cd ' -~' | /usr/bin/cut -c1-300)
      printf '%s\n' v=1 "id=$id" "boot=$session" "build=$build" "label=$label" "phase=$1" "why=$why" "percent=$percent" \
        "after=$after" "over=$over" "changed=$(/bin/date +%s)" whole=1 > "$db/state.new" \
        && /bin/chmod 644 "$db/state.new" && /bin/mv -f "$db/state.new" "$db/state"
      said=$SECONDS
    }

    """#

  private static let starter = #"""
    exec 2>&1
    # Whether launchd has the helper and will start it or runs it: 1 when it is not
    # in the list, and 2 when it has ended. Such a one may stay there, without a pid
    # and with "runs = 1"; before its start it has "runs = 0". (So 26C91's launchctl
    # prints it. It ends with 113 when there is no such job.)
    is_alive() {
      loaded=$(/bin/launchctl print "system/$job" 2>/dev/null)
      [ $? != 113 ] || return 1
      if echo "$loaded" | /usr/bin/grep -q '^[[:space:]]*pid = '; then return 0; fi
      if echo "$loaded" | /usr/bin/grep -q '^[[:space:]]*runs = [1-9]'; then return 2; fi
    }
    is_alive
    case $? in
      0) echo "error=a download is under way already"; exit 0 ;;
      2) /bin/launchctl bootout "system/$job" >/dev/null 2>&1 ;;
    esac
    # Longer than one waits for its helper and for the end of it.
    is_old() { [ -n "$(/usr/bin/find "$run" -maxdepth 0 -mmin +3 2>/dev/null)" ]; }
    if [ -e "$run" ] && ! is_old; then echo "error=a download was started just now"; exit 0; fi
    check_start || { echo "error=$bad"; exit 0; }
    # Nobody but root can write into either directory, and only the one who asks
    # can write into the pipe, without being its owner. Reading it is root's alone.
    umask 077
    # The one that makes the folder goes on; one that was started beside it
    # touches nothing. An old folder is of a helper that was cut off.
    ! is_old || /bin/rm -rf "$run"
    /bin/mkdir -p "$db" && /bin/chmod 755 "$db"
    if ! /bin/mkdir "$run" 2>/dev/null; then
      if [ -e "$run" ]; then echo "error=a download was started just now"; else echo "error=the helper's folder could not be made"; fi
      exit 0
    fi
    if ! { /bin/chmod 711 "$run" \
      && printf %s "$helper" > "$run/helper" && printf %s "$plist" > "$run/job.plist" \
      && /usr/bin/mkfifo -m 600 "$run/password" && /bin/chmod +a "user:$user allow write" "$run/password"; }; then
      /bin/rm -rf "$run"; echo "error=the helper's files could not be written"; exit 0
    fi
    /bin/rm -f "$db/state"
    if ! said=$(/bin/launchctl bootstrap system "$run/job.plist" 2>&1); then
      /bin/rm -rf "$run"; echo "error=macOS did not start the helper: $said"; exit 0
    fi
    # Soon after a login this can take long. A helper that has ended is not waited
    # for, but its word is looked for once more.
    until=$((SECONDS + wait_start)); ended=
    while :; do
      if /usr/bin/grep -qx "id=$id" "$db/state" 2>/dev/null; then echo started=1; exit 0; fi
      if [ -n "$ended" ]; then why="macOS started the helper, but it ended without a word"; break; fi
      if [ $SECONDS -ge $until ]; then why="the helper gave no sign of life in $wait_start seconds, so it was ended and nothing is downloaded. Try again when this Mac is less busy"; break; fi
      if is_alive; then /bin/sleep "$tick"; else ended=1; fi
    done
    # Its word may still come, and would look like a helper that waits for the
    # password. So it has to be gone first, and then its word goes, too. macOS kills
    # it when it has not ended after `ExitTimeOut`.
    /bin/launchctl bootout "system/$job" >/dev/null 2>&1
    until=$((SECONDS + wait_end))
    while /bin/launchctl print "system/$job" >/dev/null 2>&1; [ $? != 113 ]; do
      if [ $SECONDS -ge $until ]; then why="the helper gave no sign of life, and macOS has not ended it yet. It has no password and can't download anything"; break; fi
      /bin/sleep "$tick"
    done
    /bin/rm -rf "$run"; /bin/rm -f "$db/state"
    echo "error=$why"
    exit 0

    """#

  private static let helper = #"""
    # So that `${#line}` counts bytes.
    LC_ALL=C
    stop=; tool=; password=; way=none; login=0
    trap 'stop=1' TERM
    # No sleep from here until this ends.
    /usr/bin/caffeinate -is -w $$ &
    finish() {
      password=
      say "$1" "$2"
      # What is still in the pipe goes with it.
      exec 3>&-
      /bin/rm -rf "$run"
      # Left alone at its login window this Mac would sleep, and somebody has to
      # log in to read the result.
      while [ -z "$stop" ] && ! at_screen; do /bin/sleep "$tick"; done
      trap - TERM
      exec /bin/launchctl bootout "system/$job"
    }
    # Which way macOS's tool went, as its own process logged it. `direct`: by
    # itself, which queues nothing. `session`: it gave the update to the agent of
    # the one who is logged in, which downloads and queues it even when the tool is
    # gone. `none`: it has logged neither yet. `unknown`: the log does not answer.
    # In 26C62 the tool writes the line with "Users logged in" only when it goes by
    # itself (0x1000060ac), and OSUpdate the other one before it calls the agent
    # (0x1bfe6f034). Any other line about who is logged in counts as `session`.
    look() {
      if ! /usr/bin/log show --start "$began" --style compact --predicate 'process == "softwareupdate"' > "$run/log" 2>/dev/null; then way=unknown; return; fi
      LC_ALL=C /usr/bin/grep -a 'softwareupdate\[' "$run/log" > "$run/lines"
      if [ ! -s "$run/lines" ]; then way=unknown
      elif /usr/bin/grep -aq "handlers to SUMN" "$run/lines" \
        || /usr/bin/grep -a "Users logged in" "$run/lines" | /usr/bin/grep -avq "calling SUMac directly"; then way=session
      elif /usr/bin/grep -aq "calling SUMac directly" "$run/lines"; then way=direct
      else way=none; fi
    }
    # Writes down that macOS's tool works on this app's download, and with 1 that
    # it no longer does (`OwnDownload`).
    mark() {
      printf '%s\n' v=1 "build=$build" "began=$mine" "seen=$(/bin/date +%s)" "ended=$1" whole=1 > "$db/download.new" \
        && /bin/chmod 644 "$db/download.new" && /bin/mv -f "$db/download.new" "$db/download"
    }
    # The same after whatever ended the tool: is an install queued, or may one be
    # queued later?
    verdict() {
      # First: what is made from here on is somebody else's.
      mark 1
      after=$1
      if [ "$way" != direct ]; then /bin/sleep "$settle"; look; fi
      is_queued
      case $? in 0) finish queued "$2" ;; 1) queues=0 ;; *) queues= ;; esac
      if [ "$way" = session ] || { [ "$way" = unknown ] && [ $login = 1 ]; }; then over=1; finish unsure "$2"; fi
      [ -n "$queues" ] || finish unsure "$2"
      after=
      finish "$1" "$2"
    }
    end_tool() {
      kill -TERM $tool
      until=$((SECONDS + 5))
      while [ $SECONDS -lt $until ]; do kill -0 $tool || return; /bin/sleep "$tick"; done
      kill -KILL $tool
    } 2>/dev/null

    # Whether the app has written more, which it does when it no longer waits for
    # an answer to the password. The line written here comes after all of that, so
    # nothing of it is overlooked, and no `read` has to wait or can end too early.
    # Whatever it is, also a part of a line, it is no leave to go on.
    is_given_up() {
      echo end >&3
      IFS= read -r line <&3
      [ "$line" != end ]
    }

    # Open both ways, so that this waits for a line and not for a writer.
    exec 3<>"$run/password" || finish failed "the helper could not open its pipe"
    say password
    until=$((SECONDS + wait_password)); line=
    # A second at a time, because a signal waits for `read`. The app writes the
    # line whole, with its length: bash 3.2 loses what it has read when the time
    # is up in the middle of it.
    until IFS= read -r -t 1 line <&3; do
      line=
      [ -z "$stop" ] || finish stopped "it was stopped"
      [ $SECONDS -lt $until ] || finish stopped "\#(PrepareRun.late)"
      [ $((SECONDS - said)) -lt "$beat" ] || say password
    done
    # What the app writes in place of a password (`PrepareRefusal`).
    case "$line" in
      no:check) finish stopped "a check of the preflight failed" ;;
      no:cancelled) finish stopped "\#(PrepareRun.cancelled)" ;;
      no:warnings) finish stopped "you did not go on after the preflight's warnings" ;;
      no:unanswered) finish stopped "\#(PrepareRun.unanswered)" ;;
    esac
    password=${line#*:}
    [ "${line%%:*}" = "${#password}" ] || { line=; finish stopped "the password did not arrive whole"; }
    line=

    # The app logs out once it reads this, unless it has said before that it gave up.
    ! is_given_up || finish stopped "\#(PrepareRun.unanswered)"
    say logout
    until=$((SECONDS + wait_logout))
    while at_screen; do
      ! is_given_up || finish stopped "\#(PrepareRun.unanswered)"
      [ -z "$stop" ] || finish stopped "it was stopped"
      [ $SECONDS -lt $until ] || finish stopped "somebody stayed logged in at the screen"
      [ $((SECONDS - said)) -lt "$beat" ] || say logout
      /bin/sleep "$tick"
    done
    # The app says it before the user is told, so before a logout that follows.
    ! is_given_up || finish stopped "\#(PrepareRun.unanswered)"
    exec 3>&-
    /bin/rm -f "$run/password"
    /bin/sleep "$settle"
    check || finish stopped "$bad"
    ! at_screen || finish stopped "somebody logged in at the screen before it began"
    [ -z "$stop" ] || finish stopped "it was stopped"

    began=$(/bin/date '+%Y-%m-%d %H:%M:%S')
    # On the disk before macOS makes anything: after a power loss an empty note
    # would make somebody else's of what is ours.
    mark 0 && /bin/sync || finish failed "the helper could not write down that it begins"
    say download
    # `printf` is bash's own, so the password is in no process's arguments.
    printf '%s\n' "$password" | /usr/sbin/softwareupdate --download "$label" --user "$user" --stdinpass > "$run/output" 2>&1 &
    tool=$!
    password=
    until=$((SECONDS + work))
    while kill -0 $tool 2>/dev/null; do
      if [ -n "$stop" ]; then end_tool; verdict stopped "it was stopped, or this Mac was shut down"; fi
      if [ $SECONDS -ge $until ]; then end_tool; verdict failed "macOS took too long"; fi
      if [ $login = 0 ] && at_screen; then
        login=1
        # Once it goes by itself, a login changes nothing. Before that is known, the
        # tool has to end at once: it may not have looked yet.
        [ "$way" = direct ] || { end_tool; verdict stopped "somebody logged in at the screen too early"; }
      fi
      if [ $((SECONDS - said)) -ge "$beat" ]; then
        [ "$way" = direct ] || look
        [ "$way" != session ] || { end_tool; verdict stopped "somebody was logged in at the screen"; }
        percent=$(/usr/bin/tr '\r' '\n' < "$run/output" | /usr/bin/sed -n 's/.*Downloading: \([0-9]\{1,3\}\)\..*/\1/p' | /usr/bin/tail -1)
        mark 0
        say download
      fi
      /bin/sleep "$tick"
    done
    wait $tool; ended=$?
    last=$(/usr/bin/tr '\r' '\n' < "$run/output" | /usr/bin/grep -v '^[[:space:]]*$' | /usr/bin/tail -1)
    if [ $ended = 0 ] && /usr/bin/grep -q "Downloaded: " "$run/output"; then verdict done; fi
    case "$last" in "Failed to authenticate"*) verdict failed "macOS did not take the password" ;; esac
    verdict failed "macOS ended it with $ended: $last"

    """#

  private static let plist = """
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
    <key>Label</key><string>\(job)</string>
    <key>ProgramArguments</key><array><string>/bin/bash</string><string>-p</string><string>\(run)/helper</string></array>
    <key>RunAtLoad</key><true/>
    <key>LaunchOnlyOnce</key><true/>
    <key>ExitTimeOut</key><integer>30</integer>
    </dict></plist>

    """

  /// What an administrator runs to stop the helper. Prints `stopped=1`, or
  /// `error=WHY`.
  public static let stop = """
    job=\(job)
    db=\(PrepareRun.directory)

    """ + #"""
    /bin/launchctl kill SIGTERM "system/$job" >/dev/null 2>&1 || { echo "error=nothing is under way"; exit 0; }
    # It may be reading macOS's log, which takes a while.
    i=0
    while [ $i -lt 60 ]; do
      if ! /usr/bin/grep -qE '^phase=(password|logout|download)$' "$db/state" 2>/dev/null; then echo stopped=1; exit 0; fi
      i=$((i + 1)); /bin/sleep 1
    done
    echo "error=the helper has not stopped yet. Step 3 says when it has"
    exit 0

    """#

  /// What an administrator runs to look again whether an install is queued, after
  /// a run that ended without knowing or with one. Prints `looked=1`, or
  /// `error=WHY`. It says nothing about whose the prepared files are.
  public static let again =
    places + queue + word + #"""
    exec 2>&1
    field() { /usr/bin/sed -n "s/^$1=//p" "$db/state" 2>/dev/null; }
    phase=$(field phase)
    [ "$(field boot)" = "$session" ] || phase=
    case "$phase" in queued|unsure) ;; *) echo "error=there is nothing to look at any more"; exit 0 ;; esac
    id=$(field id); build=$(field build); label=$(field label); percent=$(field percent)
    after=$(field after); over=$(field over); because=$(field why)
    is_queued
    case $? in
      0) say queued "$because" ;;
      # Nothing yet is not nothing where macOS's agent has the update.
      1) if [ "$over" = 0 ] && [ -n "$after" ]; then end=$after; after=; say "$end" "$because"; else say unsure "$because"; fi ;;
      *) say unsure "$because" ;;
    esac
    echo looked=1
    exit 0

    """#
}
