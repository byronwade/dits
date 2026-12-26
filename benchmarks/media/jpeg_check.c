/* Independent coefficient check with libjpeg. Use on trusted test
 * fixtures only. Build with cc -O2 jpeg_check.c -ljpeg -o jpeg-check.
 * Usage: jpeg-check original.jpg edited.jpg expected_quantized_dc_shift
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <jpeglib.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "check failed at line %d: %s\n", __LINE__, #expr); \
    exit(1); } } while (0)

struct input {
    FILE *file;
    struct jpeg_decompress_struct d;
    struct jpeg_error_mgr err;
    jvirt_barray_ptr *planes;
};

static void load(struct input *in, const char *path) {
    in->file = fopen(path, "rb");
    CHECK(in->file);
    in->d.err = jpeg_std_error(&in->err);
    jpeg_create_decompress(&in->d);
    jpeg_stdio_src(&in->d, in->file);
    CHECK(jpeg_read_header(&in->d, TRUE) == JPEG_HEADER_OK);
    CHECK(in->d.data_precision == 8 && !in->d.progressive_mode && !in->d.arith_code);
    CHECK(in->d.jpeg_color_space == JCS_YCbCr || in->d.jpeg_color_space == JCS_GRAYSCALE);
    in->planes = jpeg_read_coefficients(&in->d);
    CHECK(in->planes);
}

static JBLOCKROW row(struct input *in, int plane, JDIMENSION y) {
    return in->d.mem->access_virt_barray((j_common_ptr)&in->d, in->planes[plane], y, 1, FALSE)[0];
}

static void release(struct input *in) {
    CHECK(jpeg_finish_decompress(&in->d));
    CHECK(!in->err.num_warnings);
    jpeg_destroy_decompress(&in->d);
    CHECK(fclose(in->file) == 0);
}

int main(int argc, char **argv) {
    struct input src = {0}, dst = {0};
    long long blocks[3] = {0};
    int lo = 32767, hi = -32768;
    char *end;
    CHECK(argc == 4);
    long delta = strtol(argv[3], &end, 10);
    CHECK(*argv[3] && !*end && -2047 <= delta && delta <= 2047);
    load(&src, argv[1]);
    load(&dst, argv[2]);
    CHECK(src.d.image_width == dst.d.image_width && src.d.image_height == dst.d.image_height);
    CHECK(src.d.num_components == dst.d.num_components);
    CHECK(src.d.num_components == 1 || src.d.num_components == 3);
    CHECK(src.d.jpeg_color_space == dst.d.jpeg_color_space);
    for (int c = 0; c < src.d.num_components; c++) {
        jpeg_component_info *p = &src.d.comp_info[c], *q = &dst.d.comp_info[c];
        CHECK(p->component_id == q->component_id);
        CHECK(p->h_samp_factor == q->h_samp_factor && p->v_samp_factor == q->v_samp_factor);
        CHECK(p->width_in_blocks == q->width_in_blocks && p->height_in_blocks == q->height_in_blocks);
        CHECK(p->quant_tbl_no == q->quant_tbl_no && p->quant_table && q->quant_table);
        CHECK(!memcmp(p->quant_table->quantval, q->quant_table->quantval, sizeof p->quant_table->quantval));
        for (JDIMENSION y = 0; y < p->height_in_blocks; y++) {
            JBLOCKROW a = row(&src, c, y), b = row(&dst, c, y);
            for (JDIMENSION x = 0; x < p->width_in_blocks; x++) {
                CHECK(b[x][0] - a[x][0] == (c == 0 ? delta : 0));
                for (int k = 1; k < DCTSIZE2; k++) CHECK(a[x][k] == b[x][k]);
                if (!c) {
                    if (a[x][0] < lo) lo = a[x][0];
                    if (a[x][0] > hi) hi = a[x][0];
                }
                blocks[c]++;
            }
        }
    }
    int quant = src.d.comp_info[0].quant_table->quantval[0];
    release(&dst);
    release(&src);
    printf("{\"jpeg_api\":%d,\"blocks\":[%lld,%lld,%lld],\"source_min\":%d,"
           "\"source_max\":%d,\"q\":%d,\"dc\":%ld,\"exact\":true}\n",
           JPEG_LIB_VERSION, blocks[0], blocks[1], blocks[2], lo, hi, quant, delta);
    return 0;
}
