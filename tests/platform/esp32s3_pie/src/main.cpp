// Compares ESP32-S3 PIE (SIMD) results with scalar code (FastLED/fbuild#2629).
//
// GCC never allocates the q registers and has no clobber names for them, so
// each asm block loads, computes and stores without relying on another block.

#include <Arduino.h>
#include <string.h>

namespace {

constexpr int kLanes = 8;
constexpr int kRounds = 500;

struct alignas(16) Vec {
    int16_t lane[kLanes];
};

uint32_t rng_state = 0x2629;

uint32_t next_random() {
    rng_state ^= rng_state << 13;
    rng_state ^= rng_state >> 17;
    rng_state ^= rng_state << 5;
    return rng_state;
}

// A quarter of the lanes hold values that overflow or change sign easily.
Vec random_vec() {
    static const int16_t kEdges[] = {-32768, 32767, -1, 0, 1};
    Vec v;
    for (int16_t &lane : v.lane) {
        const uint32_t r = next_random();
        lane = (r & 3) ? int16_t(r >> 16) : kEdges[(r >> 2) % 5];
    }
    return v;
}

int16_t sat16(int64_t x) {
    return x > 32767 ? 32767 : x < -32768 ? -32768 : int16_t(x);
}

int differs(const void *actual, const void *expected, size_t size) {
    return memcmp(actual, expected, size) != 0;
}

int check_load_store() {
    const Vec in[2] = {random_vec(), random_vec()};
    Vec out[3];
    memset(out, 0xA5, sizeof out);
    const Vec *src = in;
    Vec *dst = out;
    asm volatile("ee.vld.128.ip q0, %[src], 16\n"
                 "ee.vld.128.ip q1, %[src], 16\n"
                 "ee.zero.q q2\n"
                 "ee.vst.128.ip q0, %[dst], 16\n"
                 "ee.vst.128.ip q1, %[dst], 16\n"
                 "ee.vst.128.ip q2, %[dst], 16\n"
                 : [src] "+r"(src), [dst] "+r"(dst)
                 :
                 : "memory");
    const Vec zero = {};
    return differs(out, in, sizeof in) + differs(&out[2], &zero, sizeof zero) +
           (src != in + 2) + (dst != out + 3);
}

int check_saturating_math() {
    Vec a = random_vec();
    Vec b = random_vec();
    enum { kAdd, kSub, kMin, kMax, kOps };
    Vec out[kOps];
    Vec expected[kOps];
    memset(out, 0xA5, sizeof out);
    for (int i = 0; i < kLanes; ++i) {
        // QEMU clamps these sums and differences to -32767, where the ESP32-S3
        // manual says -32768 (espressif/qemu#161), so avoid that one value.
        if (a.lane[i] + b.lane[i] <= -32768 || a.lane[i] - b.lane[i] <= -32768) {
            a.lane[i] = b.lane[i] = 0;
        }
        const int32_t x = a.lane[i];
        const int32_t y = b.lane[i];
        expected[kAdd].lane[i] = sat16(x + y);
        expected[kSub].lane[i] = sat16(x - y);
        expected[kMin].lane[i] = int16_t(x < y ? x : y);
        expected[kMax].lane[i] = int16_t(x > y ? x : y);
    }
    const Vec *pa = &a;
    const Vec *pb = &b;
    Vec *dst = out;
    asm volatile("ee.vld.128.ip q0, %[a], 0\n"
                 "ee.vld.128.ip q1, %[b], 0\n"
                 "ee.vadds.s16 q2, q0, q1\n"
                 "ee.vsubs.s16 q3, q0, q1\n"
                 "ee.vmin.s16 q4, q0, q1\n"
                 "ee.vmax.s16 q5, q0, q1\n"
                 "ee.vst.128.ip q2, %[dst], 16\n"
                 "ee.vst.128.ip q3, %[dst], 16\n"
                 "ee.vst.128.ip q4, %[dst], 16\n"
                 "ee.vst.128.ip q5, %[dst], 16\n"
                 : [a] "+r"(pa), [b] "+r"(pb), [dst] "+r"(dst)
                 :
                 : "memory");
    return differs(out, expected, sizeof out);
}

// Joins two aligned loads into one unaligned vector. ee.src.q must write only
// its destination, so both source registers are stored afterwards too.
int check_unaligned_join() {
    alignas(16) uint8_t bytes[32];
    for (uint8_t &byte : bytes) {
        byte = uint8_t(next_random() >> 24);
    }
    const uint32_t offset = next_random() % 16;
    alignas(16) uint8_t out[48];
    memset(out, 0xA5, sizeof out);
    const uint8_t *src = bytes + offset;
    uint8_t *dst = out;
    asm volatile("ee.ld.128.usar.ip q0, %[src], 16\n"
                 "ee.vld.128.ip q1, %[src], 0\n"
                 "ee.src.q q2, q0, q1\n"
                 "ee.vst.128.ip q2, %[dst], 16\n"
                 "ee.vst.128.ip q0, %[dst], 16\n"
                 "ee.vst.128.ip q1, %[dst], 16\n"
                 : [src] "+r"(src), [dst] "+r"(dst)
                 :
                 : "memory");
    return differs(out, bytes + offset, 16) + differs(out + 16, bytes, 32);
}

// QACC holds eight 40-bit lanes: four in QACC_L, four in QACC_H. Each half is
// stored as its low 128 bits and its high 32 bits.
int check_accumulator() {
    const Vec in[4] = {random_vec(), random_vec(), random_vec(), random_vec()};
    const int32_t shift = int32_t(next_random() % 17);
    int64_t sum[kLanes];
    Vec narrowed;
    for (int i = 0; i < kLanes; ++i) {
        sum[i] = int64_t(in[0].lane[i]) * in[1].lane[i] +
                 int64_t(in[2].lane[i]) * in[3].lane[i];
        narrowed.lane[i] = sat16(sum[i] >> shift);
    }
    uint8_t expected[2][20];
    for (int i = 0; i < kLanes; ++i) {
        for (int byte = 0; byte < 5; ++byte) {
            expected[i / 4][(i % 4) * 5 + byte] = uint8_t(sum[i] >> (8 * byte));
        }
    }

    struct alignas(16) {
        uint8_t low[2][16];
        uint8_t high[2][4];
    } stored;
    Vec out;
    memset(&stored, 0xA5, sizeof stored);
    memset(&out, 0xA5, sizeof out);
    const Vec *src = in;
    uint8_t *low = stored.low[0];
    uint8_t *high = stored.high[0];
    Vec *dst = &out;
    asm volatile("ee.zero.qacc\n"
                 "ee.vld.128.ip q0, %[src], 16\n"
                 "ee.vld.128.ip q1, %[src], 16\n"
                 "ee.vmulas.s16.qacc q0, q1\n"
                 "ee.vld.128.ip q0, %[src], 16\n"
                 "ee.vld.128.ip q1, %[src], 16\n"
                 "ee.vmulas.s16.qacc q0, q1\n"
                 "ee.st.qacc_l.l.128.ip %[low], 16\n"
                 "ee.st.qacc_l.h.32.ip %[high], 4\n"
                 "ee.st.qacc_h.l.128.ip %[low], 16\n"
                 "ee.st.qacc_h.h.32.ip %[high], 4\n"
                 "ee.srcmb.s16.qacc q2, %[shift], 0\n"
                 "ee.vst.128.ip q2, %[dst], 16\n"
                 : [src] "+r"(src), [low] "+r"(low), [high] "+r"(high),
                   [dst] "+r"(dst)
                 : [shift] "r"(shift)
                 : "memory");
    int bad = differs(&out, &narrowed, sizeof out);
    for (int half = 0; half < 2; ++half) {
        bad += differs(stored.low[half], expected[half], 16);
        bad += differs(stored.high[half], expected[half] + 16, 4);
    }
    return bad;
}

struct Check {
    const char *name;
    int (*run)();
};

const Check kChecks[] = {
    {"load, store and zero", check_load_store},
    {"saturating add, sub, min and max", check_saturating_math},
    {"unaligned join (ee.src.q)", check_unaligned_join},
    {"accumulator (QACC)", check_accumulator},
};

}  // namespace

void setup() {
    Serial.begin(115200);
    int failed = 0;
    for (const Check &check : kChecks) {
        // Named first, so an illegal instruction shows which check it was in.
        Serial.printf("PIE_CHECK: running %s\n", check.name);
        Serial.flush();
        int mismatches = 0;
        for (int round = 0; round < kRounds; ++round) {
            mismatches += check.run();
        }
        Serial.printf("PIE_CHECK: %d mismatches in %d rounds\n", mismatches, kRounds);
        failed += mismatches != 0;
    }
    Serial.println(failed == 0 ? "PIE_CHECK: PASS" : "PIE_CHECK: FAIL");
}

void loop() {
    delay(1000);
}
