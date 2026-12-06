#!/usr/bin/env bash
# What Linux sees on the box, to check the loader's inventory against: run it
# from an Ubuntu live session on the box, as root.
#
#     sudo bash linux-report.sh | tee linux-report.txt
#
# It only reads: the firmware's tables, sysfs, CPUID and the kernel log. It
# ends with the inventory's lines as Linux sees them, in the inventory's
# format and order, all but memory, so the two compare with diff. Serial
# numbers, MAC and IP addresses are left out, so the report can be committed.
set -uo pipefail
# Byte-wise matching, and the same output whatever the session's language.
export LC_ALL=C

if [[ $EUID -ne 0 ]]; then
    echo "linux-report: run it as root (sudo), to read the firmware tables and the kernel log" >&2
    exit 1
fi

have() { command -v "$1" >/dev/null 2>&1; }
tab=$'\t'
section() { printf '\n== %s\n' "$1"; }

# The inventory's lines, as Linux sees them, for the end of the report.
inventory=()

# The kernel log since boot, without timestamps.
klog=$(journalctl -k -b -o cat --no-pager 2>/dev/null)
if [[ -z $klog || $klog == "-- No entries --" ]]; then
    klog=$(dmesg 2>/dev/null | sed -E 's/^\[[ 0-9.]+\] //')
fi

# A field of /proc/cpuinfo, from the first CPU.
cpuinfo() { awk -F'\t+: ' -v key="$1" '$1 == key { print $2; exit }' /proc/cpuinfo; }

# CPUID through the kernel's cpuid driver, where the read position is the
# leaf: EAX, EBX, ECX and EDX as 16 raw bytes, or as decimal numbers.
cpuid_raw() { dd if=/dev/cpu/0/cpuid bs=16 count=1 skip="$(($1))" iflag=skip_bytes status=none 2>/dev/null; }
cpuid() { cpuid_raw "$1" | od -A n -t u4 | xargs; }

echo "linux-report: $(date -u +%Y-%m-%d), kernel $(uname -r)"

section "firmware"
if have dmidecode; then
    dmidecode -t bios | grep -E "^$tab(Vendor|Version|Release Date|BIOS Revision|Firmware Revision):"
    dmidecode -t system | grep -E "^$tab(Manufacturer|Product Name|Version|SKU Number|Family):"
    dmidecode -t baseboard | grep -E "^$tab(Manufacturer|Product Name|Version):"
else
    echo "dmidecode is missing"
fi
if [[ -d /sys/firmware/efi ]]; then echo "booted: UEFI"; else echo "booted: legacy BIOS"; fi

section "memory"
if have dmidecode; then
    fields="Size|Form Factor|Locator|Type|Speed|Manufacturer|Part Number"
    fields+="|Configured Memory Speed|Configured Voltage"
    dmidecode -t 17 | grep -E "^$tab($fields):"
fi
grep -E '^MemTotal:' /proc/meminfo
ram=0 acpi=0 end=0 entries=0
for entry in /sys/firmware/memmap/*; do
    [[ -r $entry/type ]] || continue
    entries=$((entries + 1))
    type=$(<"$entry/type")
    start=$(($(<"$entry/start")))
    last=$(($(<"$entry/end")))
    case $type in
        "System RAM") ram=$((ram + last - start + 1)) ;;
        "ACPI Tables" | "ACPI Non-volatile Storage") acpi=$((acpi + last - start + 1)) ;;
        *) continue ;;
    esac
    if ((last + 1 > end)); then end=$((last + 1)); fi
done
if ((entries > 0)); then
    printf 'memory: %d MiB of System RAM and %d MiB of ACPI memory, RAM ends at %#x, %d map entries\n' \
        $((ram >> 20)) $((acpi >> 20)) "$end" "$entries"
    echo "(Linux merges neighboring entries of the same type, so it lists fewer than the UEFI map)"
fi

section "cpu"
modprobe cpuid 2>/dev/null
cpu=$(printf 'cpu: %s, family %d, model %#x, stepping %d' \
    "$(cpuinfo vendor_id)" "$(cpuinfo 'cpu family')" "$(cpuinfo model)" "$(cpuinfo stepping)")
inventory+=("$cpu: $(cpuinfo 'model name')")
echo "microcode: $(cpuinfo microcode)"
flags=" $(cpuinfo flags) "
if [[ $flags == *" hypervisor "* ]]; then
    # The vendor is EBX, ECX and EDX of leaf 0x4000_0000, as text.
    vendor=$(cpuid_raw 0x40000000 | tail -c 12 | tr -d '\0')
    inventory+=("hypervisor: ${vendor:-present}")
else
    inventory+=("hypervisor: none")
fi
# The inventory's names and order, each with Linux's name for it.
has="has:" lacks="lacks:"
for pair in sse4.2:sse4_2 popcnt:popcnt movbe:movbe aes:aes sha:sha_ni rdrand:rdrand \
    rdseed:rdseed avx:avx avx2:avx2 fma:fma bmi1:bmi1 bmi2:bmi2 lzcnt:abm x2apic:x2apic \
    tsc-deadline:tsc_deadline_timer invariant-tsc:nonstop_tsc; do
    if [[ $flags == *" ${pair#*:} "* ]]; then has+=" ${pair%%:*}"; else lacks+=" ${pair%%:*}"; fi
done
inventory+=("$has" "$lacks")
echo "flags: $(cpuinfo flags)"

section "tsc"
if [[ -r /dev/cpu/0/cpuid ]]; then
    read -r eax ebx ecx _ <<<"$(cpuid 0)"
    if ((eax >= 0x15)); then
        read -r eax ebx ecx _ <<<"$(cpuid 0x15)"
        if ((eax > 0 && ebx > 0 && ecx > 0)); then
            inventory+=("tsc: CPUID 0x15: crystal $ecx Hz, ratio $ebx/$eax, so $((ecx * ebx / eax)) Hz")
        else
            inventory+=("tsc: CPUID 0x15: crystal $ecx Hz, ratio $ebx/$eax, no frequency")
        fi
    else
        inventory+=("tsc: no CPUID leaf 0x15")
    fi
    read -r eax ebx ecx _ <<<"$(cpuid 0)"
    if ((eax >= 0x16)); then
        read -r eax ebx ecx _ <<<"$(cpuid 0x16)"
        echo "CPUID 0x16: base $eax MHz, maximum $ebx MHz, bus $ecx MHz"
    fi
else
    echo "no /dev/cpu/0/cpuid: the cpuid module didn't load"
    inventory+=("tsc: unknown, without the cpuid module")
fi
grep -E '^tsc: |^clocksource: Switched' <<<"$klog"
echo "current clocksource: $(</sys/devices/system/clocksource/clocksource0/current_clocksource)"

section "acpi"
rsdp=$(grep -m1 -o -E 'ACPI: RSDP 0x[0-9A-Fa-f]+' <<<"$klog" | awk '{ print $3 }')
if [[ -n $rsdp ]]; then
    inventory+=("$(printf 'acpi: RSDP at %#x' "$rsdp")")
else
    inventory+=("acpi: no RSDP in the kernel log")
fi
if [[ -d /sys/firmware/acpi/tables ]]; then
    echo "tables: $(find /sys/firmware/acpi/tables -maxdepth 1 -type f -printf '%f\n' | sort | xargs)"
fi

section "serial ports"
grep -E 'ttyS[0-9]+ at ' <<<"$klog"
line="com ports:" separator=" "
for base in 0x3f8 0x2f8 0x3e8 0x2e8; do
    if grep -q -E "ttyS[0-9]+ at I/O $base " <<<"$klog"; then answer=yes; else answer=no; fi
    line+="$separator$base $answer"
    separator=", "
done
inventory+=("$line")

section "pci"
if have lspci; then
    lspci -nn
else
    for device in /sys/bus/pci/devices/*; do
        echo "${device##*/} $(<"$device/vendor"):$(<"$device/device") class $(<"$device/class")"
    done
fi

section "network"
for interface in /sys/class/net/*; do
    name=${interface##*/}
    [[ -e $interface/device ]] || continue
    driver=$(basename "$(readlink -f "$interface/device/driver")")
    speed=$(cat "$interface/speed" 2>/dev/null) || speed="?"
    echo "$name: driver $driver, $(<"$interface/operstate"), $speed Mb/s"
done

section "usb"
if have lsusb; then lsusb; lsusb -t; else echo "lsusb is missing"; fi

section "tpm"
table=/sys/firmware/acpi/tables/TPM2
if [[ -r $table ]]; then
    # The TPM2 table's start method: a 32-bit field at offset 48.
    method=$(od -A n -t u4 -j 48 -N 4 "$table" | xargs)
    case $method in
        6) kind="the FIFO (TIS) interface, usual for a discrete TPM" ;;
        7) kind="the CRB interface, usual for a firmware TPM such as Intel PTT" ;;
        8) kind="CRB with an ACPI start method" ;;
        *) kind="see the TCG ACPI specification" ;;
    esac
    echo "ACPI TPM2 table: start method $method, $kind"
else
    echo "ACPI TPM2 table: none"
fi
if [[ -e /sys/firmware/acpi/tables/TCPA ]]; then echo "ACPI TCPA table: present (TPM 1.2)"; fi
found=no
for device in /sys/class/tpm/tpm*; do
    [[ -e $device ]] || continue
    found=yes
    echo "${device##*/}: TPM $(cat "$device/tpm_version_major" 2>/dev/null || echo '?')"
done
if [[ $found == no ]]; then echo "no TPM device"; fi
grep -i -E '\btpm' <<<"$klog"

section "secure boot"
efivars=/sys/firmware/efi/efivars
global=8be4df61-93ca-11d2-aa0d-00e098032b8c
for name in SecureBoot SetupMode; do
    # Each variable starts with 4 bytes of attributes, then its value.
    if [[ -r $efivars/$name-$global ]]; then
        echo "$name: $(od -A n -t u1 -j 4 -N 1 "$efivars/$name-$global" | xargs)"
    fi
done
# A key's readable strings, which include the names in its certificate, and a
# warning if it's AMI's test key. A certificate kept as DER has its names in
# plain text. One kept as PEM text, as this box's factory default is, is base64
# between BEGIN and END lines, so that part is decoded first.
show_key() {
    local name=$1 file=$2 advice=$3 strings=""
    if grep -a -q -e '-----BEGIN' "$file"; then
        strings=$(tr '\r' '\n' <"$file" | sed -n '/-----BEGIN/,/-----END/{/-----/d;p}' |
            base64 -d -i 2>/dev/null | grep -a -o -E '[[:print:]]{6,}')
    fi
    if [[ -z $strings ]]; then
        strings=$(grep -a -o -E '[[:print:]]{6,}' "$file")
    fi
    echo "$name, its readable strings:"
    grep -E '[A-Za-z]{3}' <<<"$strings" | head -n 12 | sed 's/^/  /'
    if grep -q -i 'DO NOT TRUST' <<<"$strings"; then
        echo "$name: an AMI test key (DO NOT TRUST), the PKfail problem: $advice"
    fi
}
pk=$efivars/PK-$global
if [[ -r $pk ]]; then
    show_key "platform key" "$pk" "look for a newer BIOS"
else
    echo "platform key: none (the firmware is in setup mode, or this isn't UEFI)"
fi
# The factory default, which setup enrolls when told to restore the factory
# keys. With no platform key enrolled there's nothing else to check, but this
# says whether restoring the defaults would bring in AMI's test key.
pkdefault=$efivars/PKDefault-$global
if [[ -r $pkdefault ]]; then
    show_key "factory default platform key (PKDefault)" "$pkdefault" \
        "don't restore the factory keys, and look for a newer BIOS"
else
    echo "factory default platform key (PKDefault): none"
fi

section "watchdog and super i/o"
for device in /sys/class/watchdog/watchdog*; do
    [[ -e $device ]] || continue
    echo "${device##*/}: $(cat "$device/identity" 2>/dev/null || echo '?')"
done
grep -i -E 'nct6|w836|iTCO_wdt' <<<"$klog"

section "thermal, now"
for zone in /sys/class/thermal/thermal_zone*; do
    [[ -r $zone/temp ]] || continue
    temp=$(cat "$zone/temp" 2>/dev/null) || continue
    echo "$(<"$zone/type"): $((temp / 1000)) C"
done

section "the inventory's lines, as Linux sees them"
echo "inventory:"
printf '  %s\n' "${inventory[@]}"
