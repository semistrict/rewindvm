#!/bin/sh
set -eu

export PATH=/bin:/usr/bin:/rewind/tools/bin
export HOME=/tmp
export TMPDIR=/tmp
export REWIND_HOME=/tmp/l2-rewind-home
mkdir -p "$REWIND_HOME"

test -c /dev/kvm
test -c /dev/hvc0
test -c /dev/hwrng

export REWIND_KERNEL=/opt/nested/vmlinux
export REWIND_INITRD=/opt/nested/initrd

/opt/nested/rewind run \
    --root /opt/nested/busybox.erofs \
    --mem 128 \
    --epoch 1700000000 \
    --seed 42 \
    --clock exits \
    --cpu "${REWIND_L2_CPU:-v3}" \
    --name l2-x86-standalone \
    -- /bin/sh -c 'set -eu; echo "L2_UNAME=$(uname -m)"; test -c /dev/hvc0; test -c /dev/hwrng; sleep 1; echo L2_LINUX_KERNEL_OK'

L2_RUN_ID=""
for d in "$REWIND_HOME/runs"/*; do
    L2_RUN_ID=$(basename "$d")
    break
done
test -n "$L2_RUN_ID"
/opt/nested/rewind replay "$L2_RUN_ID" --machine every
echo "L2_NESTED_REWIND_X86_OK"
