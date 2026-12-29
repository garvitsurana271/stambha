// The shell script behind the preflight, which Stambha.app runs as root after
// macOS asks for an administrator's password, and the AppleScript that asks.
import Foundation

public enum AdministratorScript {
  /// Finds the paired recoveryOS volume (`dev`, the one Recovery volume of the
  /// booted system's APFS container; nothing when there are none or several),
  /// its BaseSystem directory for the booted system's volume group, and the
  /// booted system's boot directory there (`hash`).
  static let locate = #"""
    group=$(/usr/sbin/diskutil info / 2>/dev/null | /usr/bin/awk -F': *' '/APFS Volume Group/{print $2}' | /usr/bin/tr -d ' ')
    container() { /usr/sbin/diskutil info "$1" 2>/dev/null | /usr/bin/sed -n 's/^ *Part of Whole: *\(disk[0-9]*\) *$/\1/p'; }
    system=$(container /); dev=
    for d in $(/usr/sbin/diskutil list internal 2>/dev/null | /usr/bin/awk '/APFS Volume Recovery/ && $NF ~ /^disk[0-9]+s[0-9]+$/{print $NF}'); do
      [ -n "$system" ] && [ "$(container "$d")" = "$system" ] || continue
      if [ -n "$dev" ]; then dev=; break; fi
      dev=$d
    done
    mountpoint() { /usr/sbin/diskutil info "$dev" 2>/dev/null | /usr/bin/sed -n 's/^ *Mount Point: *\(\/.*\)$/\1/p'; }
    hash=$(/usr/sbin/ioreg -p IODeviceTree -n chosen -r -k boot-manifest-hash 2>/dev/null | /usr/bin/grep -o '"boot-manifest-hash" = <[0-9a-f]*>' | /usr/bin/grep -oE '[0-9a-f]{96}' | /usr/bin/tr a-f A-F)

    """# + helpers

  /// Whether a file is a UDIF disk image (its `koly` trailer), a file's size, and
  /// whether an update is prepared.
  ///
  /// `intact FILE` reads a whole UDIF image: 0 when its data has the CRC-32 its
  /// trailer records and its block list is there, 1 when not, 2 when it records
  /// none. A BaseSystem's data is stored as it is. `part` leaves `tail` out for a
  /// part at the start: `tail -c +1` takes minutes for a BaseSystem, byte by byte.
  static let helpers = #"""
    udif() { [ "$(/usr/bin/tail -c 512 "$1" | /usr/bin/head -c 4)" = koly ]; }
    size() { /usr/bin/stat -f %z "$1"; }
    crc() { /usr/bin/cksum -o 3 | /usr/bin/awk '{print $1}'; }
    part() { if [ "$2" -eq 0 ]; then /usr/bin/head -c "$3" "$1"; else /usr/bin/tail -c "+$(($2 + 1))" "$1" | /usr/bin/head -c "$3"; fi; }
    field() { /usr/bin/tail -c 512 "$1" | /usr/bin/od -An -v -tu1 -j "$2" -N "$3" | /usr/bin/awk '{for (i = 1; i <= NF; i++) n = n * 256 + $i} END {printf "%.0f", n}'; }
    intact() {
      local end at count list text n
      udif "$1" || return 1
      end=$(($(size "$1") - 512)); at=$(field "$1" 24 8); count=$(field "$1" 32 8); list=$(field "$1" 216 8); text=$(field "$1" 224 8)
      for n in "$at" "$count" "$list" "$text"; do [ "$n" -le "$end" ] 2>/dev/null || return 1; done
      [ "$count" -gt 0 ] && [ $((at + count)) -le "$end" ] && [ "$text" -gt 0 ] && [ $((list + text)) -le "$end" ] || return 1
      [ "$(field "$1" 80 4)" = 2 ] || return 2
      [ $(part "$1" "$list" "$text" | /usr/bin/tr -d '\000' | /usr/bin/wc -c) -eq "$text" ] || return 1
      part "$1" "$list" "$text" | /usr/bin/grep '</plist>' >/dev/null || return 1
      [ "$(part "$1" "$at" "$count" | crc)" = "$(field "$1" 88 4)" ]
    }
    updates_mounted() { /sbin/mount | /usr/bin/grep -F " on "/System/Volumes/Update" (" >/dev/null; }
    prepared() {
      for update in /System/Volumes/Update/softwareupdate.* /System/Volumes/Update/SFR/softwareupdate.*; do
        [ -e "$update" ] && return 0
      done
      return 1
    }

    """#

  /// `asked` tells whether the next start enters an update, and says so.
  static let asked = #"""
    asked() {
      case "$(/usr/sbin/nvram boot-command 2>/dev/null)" in *upgrade*) echo "error=the next start enters an update"; return 0 ;; esac
      return 1
    }

    """#

  /// `owner` tells whether the user at the screen owns the system volume, as
  /// `diskutil` lists it: `yes`, `no`, or `unknown` when the list or the user's
  /// line in it can't be read, or none in it says who owns the volume. It prints
  /// no name and no identifier. `dscl` is given the name, and no program the
  /// identifier.
  static let owner = #"""
    owner() {
      local name
      name=$(/usr/bin/stat -f %Su /dev/console 2>/dev/null)
      {
        /usr/bin/dscl . -read "/Users/$name" GeneratedUID 2>/dev/null | /usr/bin/awk '/^GeneratedUID:/ {print "me", $2}'
        /usr/sbin/diskutil apfs listUsers / 2>/dev/null
      } | /usr/bin/awk '
        $1 == "me" { me = toupper($2); next }
        NF > 1 && $(NF - 1) == "+--" { here = me != "" && toupper($NF) == me; if (here) listed = 1; next }
        /Volume Owner: (Yes|No)/ { any = 1; if (here) own = ($0 ~ /: Yes/) ? "yes" : "no" }
        END { if (own) print own; else if (me != "" && any && !listed) print "no"; else print "unknown" }'
    }

    """#

  /// Read-only facts for `Preflight`, one `key=value` per line. Mounts the
  /// Recovery volume read-only when it is not mounted, and unmounts it after.
  public static let probe = locate + owner + #"""
    echo "os.version=$(/usr/bin/sw_vers -productVersion)"
    echo "os.build=$(/usr/bin/sw_vers -buildVersion)"
    echo "owner=$(owner)"
    mounted=0; mp=
    if [ -n "$dev" ]; then
      mp=$(mountpoint)
      if [ -z "$mp" ]; then /usr/sbin/diskutil mount readOnly "$dev" >/dev/null 2>&1 && mounted=1; mp=$(mountpoint); fi
    fi
    if [ -n "$mp" ] && [ -n "$group" ] && [ -d "$mp/$group" ]; then
      echo "recovery.mounted=1"
      fw="$mp/$group/usr/standalone/firmware"; shared="$fw/arm64eBaseSystem.dmg"; staged="$shared.staged"
      if [ -s "$shared" ]; then echo "recovery.shared.size=$(size "$shared")"; udif "$shared" && echo "recovery.shared.udif=1"; fi
      intact "$shared"; case $? in 0) echo "recovery.shared.intact=yes" ;; 1) echo "recovery.shared.intact=no" ;; esac
      if [ -e "$staged" ]; then echo "recovery.staged.size=$(size "$staged")"; fi
      if [ -n "$hash" ]; then
        bd="$mp/$group/boot/$hash/usr/standalone/firmware"
        if [ ! -d "$bd" ]; then echo "recovery.link=nodir"
        else
          target=$(cd "$bd" && /bin/realpath arm64eBaseSystem.dmg 2>/dev/null)
          want=$(/bin/realpath "$shared" 2>/dev/null)
          if [ -z "$target" ]; then echo "recovery.link=broken"
          elif [ "$target" = "$want" ]; then echo "recovery.link=shared"
          else echo "recovery.link=other:$(/usr/bin/basename "$target")"; fi
        fi
      fi
    fi
    [ $mounted = 1 ] && /usr/sbin/diskutil unmount "$dev" >/dev/null 2>&1
    for n in boot-command ota-result ota-failure-reason; do
      v=$(/usr/sbin/nvram "$n" 2>/dev/null | /usr/bin/cut -f2- | /usr/bin/head -c 120)
      [ -n "$v" ] && echo "nvram.$n=$v"
    done
    updates_mounted && echo "update.volume=1"
    prepared && echo "update.prepared=1"
    echo "space.free.gb=$(/bin/df -g /System/Volumes/Data 2>/dev/null | /usr/bin/awk 'NR==2{print $4}')"
    """#

  /// What a script that did not do its work said: its `error=` text, else
  /// everything it printed, else nil.
  public static func problem(_ output: String) -> String? {
    if let error = PreflightFacts(probeOutput: output)["error"] {
      return error.prefix(1).uppercased() + error.dropFirst() + "."
    }
    let text = output.trimmingCharacters(in: .whitespacesAndNewlines)
    return text.isEmpty ? nil : text
  }
  static func shellQuoted(_ text: String) -> String {
    "'" + text.replacingOccurrences(of: "'", with: #"'\''"#) + "'"
  }

  /// AppleScript that runs `shell` as root after asking for an administrator
  /// password. `-p`: bash takes no functions and no file to run first from the
  /// environment, which is the user's.
  public static func administratorAppleScript(_ shell: String) -> String {
    let literal = shell.replacingOccurrences(of: "\\", with: "\\\\")
      .replacingOccurrences(of: "\"", with: "\\\"")
      .replacingOccurrences(of: "\n", with: "\\n")
    return
      "do shell script \"/bin/bash -p -c \" & quoted form of \"\(literal)\" with administrator privileges"
  }
}
