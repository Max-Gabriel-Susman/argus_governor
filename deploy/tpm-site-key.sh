#!/usr/bin/env bash
# The site's own key, held by the TPM: an ECC P-256 signing key that the TPM
# uses only while chosen PCRs hold the values they held when it was made.
#
#     deploy/tpm-site-key.sh create DIR [PCRS]   makes the key, as root
#     deploy/tpm-site-key.sh public DIR          prints its public key (PEM)
#     deploy/tpm-site-key.sh sign DIR            signs stdin: a DER ECDSA
#                                                signature of its SHA-256 on stdout
#
# PCRS is a PCR selection in tpm2-tools' form, sha256:0,7 by default: the
# firmware (0) and the Secure Boot policy (7). The key's private part never
# leaves the TPM in the clear. DIR holds it wrapped by the TPM's storage key
# (key.priv), its public part (key.pub, key.pem) and the selection (pcrs),
# none of them secret: they're useless without this TPM, in the state the
# PCRs record.
#
# Why ECC: the box's TPM, an Infineon SLB9665 at firmware 5.51, has the ROCA
# flaw (CVE-2017-15361), which makes the RSA keys it generates factorable
# from their public key. Its ECC keys aren't affected, so nothing here asks
# it for an RSA key: the storage key above the site key is ECC P-256 too.
#
# The updater signs with it through --key-command: given the certificate
# the fleet's authority issues for key.pem, with
#     --cert site.crt --key-command "/opt/governor/deploy/tpm-site-key.sh sign DIR"
# its TLS handshakes are signed by the TPM. When the firmware or the Secure
# Boot keys change (a BIOS update, or enrolling the project's own keys), the
# PCRs change and the key stops working, by design: make a new one after
# the change and have the authority issue a certificate for it.
#
# The tools talk to the TPM through tpm2-tools' default, /dev/tpmrm0, or
# whatever TPM2TOOLS_TCTI names (the test points it at swtpm).

set -euo pipefail

usage() {
    echo "usage: deploy/tpm-site-key.sh create DIR [PCRS] | public DIR | sign DIR" >&2
    exit 2
}

(($# >= 2)) || usage
command=$1
dir=$2

work=$(mktemp -d)
trap 'flush; rm -rf "$work"' EXIT

# Each tool saves the object it made to a context file, which the next tool
# loads again. Under the kernel's resource manager (/dev/tpmrm0) an object
# goes when its connection closes; talking to a TPM directly, as the test
# does with swtpm, it stays and the TPM's few object slots fill up. So the
# objects this connection holds are flushed after each step: the context
# files keep them. Sessions too: a policy session the TPM refused to sign
# under stays loaded otherwise.
flush() {
    tpm2_flushcontext -t >/dev/null 2>&1 || true
    tpm2_flushcontext -l >/dev/null 2>&1 || true
    tpm2_flushcontext -s >/dev/null 2>&1 || true
}

# The storage key the site key lives under: an ECC P-256 primary key in the
# owner hierarchy, the same each time it's made from the same template, so
# nothing has to be kept in the TPM between uses.
primary() {
    tpm2_createprimary --quiet -C o -g sha256 -G ecc256:aes128cfb -c "$work/primary.ctx" >/dev/null
    flush
}

load() {
    primary
    tpm2_load --quiet -C "$work/primary.ctx" -u "$dir/key.pub" -r "$dir/key.priv" -c "$work/key.ctx" >/dev/null
    flush
}

case "$command" in
    create)
        (($# <= 3)) || usage
        pcrs=${3:-sha256:0,7}
        [[ "$pcrs" =~ ^sha256:[0-9]+(,[0-9]+)*$ ]] || {
            echo "tpm-site-key: $pcrs isn't a selection like sha256:0,7" >&2
            exit 2
        }
        if [[ -e "$dir/key.priv" ]]; then
            echo "tpm-site-key: $dir already holds a key; make a new one in an empty directory" >&2
            exit 1
        fi
        mkdir -p "$dir"
        primary
        # The policy: the PCRs as they are now.
        tpm2_pcrread --quiet -o "$work/pcrs.bin" "$pcrs" >/dev/null
        tpm2_createpolicy --quiet --policy-pcr -l "$pcrs" -f "$work/pcrs.bin" -L "$work/policy" >/dev/null
        # Without userwithauth, the key has no password route around the
        # policy: the PCRs are the only way to use it. Without decrypt and
        # restricted, it signs whatever digest it's given and nothing else.
        tpm2_create --quiet -C "$work/primary.ctx" -G ecc256:ecdsa-sha256 -g sha256 -L "$work/policy" \
            -a "fixedtpm|fixedparent|sensitivedataorigin|sign" \
            -u "$dir/key.pub" -r "$dir/key.priv" >/dev/null
        flush
        echo "$pcrs" >"$dir/pcrs"
        tpm2_load --quiet -C "$work/primary.ctx" -u "$dir/key.pub" -r "$dir/key.priv" -c "$work/key.ctx" >/dev/null
        flush
        tpm2_readpublic --quiet -c "$work/key.ctx" -f pem -o "$dir/key.pem" >/dev/null
        echo "tpm-site-key: made an ECC P-256 key in $dir, usable while $pcrs holds what it holds now"
        ;;
    public)
        (($# == 2)) || usage
        cat "$dir/key.pem"
        ;;
    sign)
        (($# == 2)) || usage
        pcrs=$(cat "$dir/pcrs")
        load
        openssl dgst -sha256 -binary >"$work/digest"
        tpm2_startauthsession --quiet --policy-session -S "$work/session.ctx" >/dev/null
        if ! tpm2_policypcr --quiet -S "$work/session.ctx" -l "$pcrs" >/dev/null ||
            ! tpm2_sign --quiet -c "$work/key.ctx" -g sha256 -s ecdsa -d -f plain \
                -p "session:$work/session.ctx" -o "$work/signature" "$work/digest" >/dev/null 2>"$work/error"; then
            tpm2_flushcontext "$work/session.ctx" >/dev/null 2>&1 || true
            flush
            echo "tpm-site-key: the TPM refused to sign (the PCRs may have changed since the key was made): $(tail -n 1 "$work/error" 2>/dev/null)" >&2
            exit 1
        fi
        tpm2_flushcontext "$work/session.ctx" >/dev/null 2>&1 || true
        cat "$work/signature"
        ;;
    *) usage ;;
esac
