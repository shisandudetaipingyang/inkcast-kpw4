CC          ?= gcc
ARM_CC      ?= arm-linux-gnueabihf-gcc
ARM_OBJDUMP ?= arm-linux-gnueabihf-objdump
ARM_READELF ?= arm-linux-gnueabihf-readelf
ARM_STRIP   ?= arm-linux-gnueabihf-strip
QEMU_ARM    ?= qemu-arm

OUT         ?= build
CFLAGS_BASE := -O2 -Wall -Wextra -Werror -std=gnu11 -Isrc -I../proto
CFLAGS_ARM  := $(CFLAGS_BASE) -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard

CORE_SRCS   := src/hmac_sha256.c src/lz4_min.c src/tile_decode.c src/epdc.c src/touch.c
FULL_SRCS   := $(CORE_SRCS) src/net.c src/snapshot.c src/hud.c
NEON_SRCS   := src/neon_unpack.S

.PHONY: all test-host test-arm probe-arm client-host client-arm clean

all: test-host test-arm probe-arm client-host client-arm

test-host:
	@mkdir -p $(OUT)/host
	$(CC) $(CFLAGS_BASE) $(CORE_SRCS) tests/test_golden_c.c -o $(OUT)/host/test_golden_c -lpthread
	$(OUT)/host/test_golden_c ../proto/golden/vectors_v1.bin
	$(CC) $(CFLAGS_BASE) $(CORE_SRCS) src/probe.c -o $(OUT)/host/kpw4-probe -lpthread
	$(OUT)/host/kpw4-probe --dry-run

test-arm:
	@mkdir -p $(OUT)/arm
	$(ARM_CC) $(CFLAGS_ARM) -static $(CORE_SRCS) $(NEON_SRCS) tests/test_golden_c.c -o $(OUT)/arm/test_golden_c_arm -lpthread
	@IDIV=$$($(ARM_OBJDUMP) -d $(OUT)/arm/test_golden_c_arm | grep -cE '[[:space:]](sdiv|udiv)[[:space:]]' || true); \
	echo "TEST_GOLDEN_ARM_IDIV=$$IDIV"; test "$$IDIV" -eq 0
	$(QEMU_ARM) $(OUT)/arm/test_golden_c_arm ../proto/golden/vectors_v1.bin

probe-arm:
	@mkdir -p $(OUT)/arm
	$(ARM_CC) $(CFLAGS_ARM) -static $(CORE_SRCS) $(NEON_SRCS) src/probe.c -o $(OUT)/arm/kpw4-probe-arm -lpthread
	@IDIV=$$($(ARM_OBJDUMP) -d $(OUT)/arm/kpw4-probe-arm | grep -cE '[[:space:]](sdiv|udiv)[[:space:]]' || true); \
	echo "KPW4_PROBE_ARM_IDIV=$$IDIV"; test "$$IDIV" -eq 0
	@$(ARM_READELF) -n $(OUT)/arm/kpw4-probe-arm | grep -q "ABI: 3.2.0" && echo "KPW4_PROBE_ABI=3.2.0_OK"
	$(ARM_STRIP) $(OUT)/arm/kpw4-probe-arm
	@SZ=$$(stat -c%s $(OUT)/arm/kpw4-probe-arm); echo "KPW4_PROBE_ARM_SIZE=$$SZ"; test "$$SZ" -le 1048576
	$(QEMU_ARM) $(OUT)/arm/kpw4-probe-arm --dry-run

client-host:
	@mkdir -p $(OUT)/host
	$(CC) $(CFLAGS_BASE) $(FULL_SRCS) src/main.c -o $(OUT)/host/inkcast-kpw4 -lpthread

client-arm:
	@mkdir -p $(OUT)/arm
	$(ARM_CC) $(CFLAGS_ARM) -static $(FULL_SRCS) $(NEON_SRCS) src/main.c -o $(OUT)/arm/inkcast-kpw4-arm -lpthread
	@IDIV=$$($(ARM_OBJDUMP) -d $(OUT)/arm/inkcast-kpw4-arm | grep -cE '[[:space:]](sdiv|udiv)[[:space:]]' || true); \
	echo "INKCAST_CLIENT_ARM_IDIV=$$IDIV"; test "$$IDIV" -eq 0
	@$(ARM_READELF) -n $(OUT)/arm/inkcast-kpw4-arm | grep -q "ABI: 3.2.0" && echo "INKCAST_CLIENT_ABI=3.2.0_OK"
	$(ARM_STRIP) $(OUT)/arm/inkcast-kpw4-arm
	@SZ=$$(stat -c%s $(OUT)/arm/inkcast-kpw4-arm); echo "INKCAST_CLIENT_ARM_SIZE=$$SZ"; test "$$SZ" -le 1048576

clean:
	rm -rf $(OUT)
