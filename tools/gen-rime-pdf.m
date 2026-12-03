// 生成输入法菜单栏 / 输入源列表图标 rime.pdf
//
//   clang -x objective-c -framework CoreText -framework CoreGraphics \
//         -framework Foundation -o gen-rime-pdf gen-rime-pdf.m
//   ./gen-rime-pdf out.pdf [#徽章色]
//
// 结构对齐 WeType 的 menu_icon.pdf：16x16pt 圆角徽章 + 「衡」字【镂空】。
//
// 为什么必须镂空（实测踩坑）：
//   macOS 对第三方输入法图标按 template 处理，只看 alpha 通道。
//   白字画在不透明底色上 → 整块不透明 → template 化后是实心方块，字彻底消失。
//   WeType 的 PDF 内容流是纯黑路径 + 反向绕向镂空，没有颜色、没有嵌入字体。
//   另外不能用文本操作符（BT/Tj + 嵌入字体子集），光栅化时会被忽略。
//
// 为什么用反转路径而不是镜像：
//   徽章和字形要合并成一条路径用 nonzero winding 填充，子路径绕向相反才成洞。
//   CoreText 字形路径和 CGPathCreateWithRoundedRect 绕向相同，直接合并没有洞。
//   用 ScaleCTM(-1,1) 镜像确实能翻转绕向，但会把「衡」字本身左右镜像 —— 不行。
//   所以这里用 CGPathApply 逐子路径逆序输出：几何完全不变，只反转绕向。
#import <CoreText/CoreText.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <stdlib.h>

static void hex2comps(NSString *hex, CGFloat out[3]) {
    NSString *h = [hex stringByReplacingOccurrencesOfString:@"#" withString:@""];
    if (h.length != 6) h = @"344dbe";
    unsigned v = (unsigned)strtoul([h UTF8String], NULL, 16);
    out[0] = ((v >> 16) & 0xff) / 255.0;
    out[1] = ((v >> 8) & 0xff) / 255.0;
    out[2] = (v & 0xff) / 255.0;
}

enum { SEG_LINE = 0, SEG_QUAD = 1, SEG_CUBIC = 2 };
enum { MAXSEG = 8192 };

typedef struct {
    CGMutablePathRef dst;
    CGPoint p[MAXSEG + 1];
    CGPoint c1[MAXSEG], c2[MAXSEG];
    int type[MAXSEG];
    int nseg;
} Sub;

static void flushSub(Sub *s) {
    if (s->nseg == 0) return;
    CGPathMoveToPoint(s->dst, NULL, s->p[s->nseg].x, s->p[s->nseg].y);
    for (int i = s->nseg - 1; i >= 0; i--) {
        if (s->type[i] == SEG_CUBIC)
            CGPathAddCurveToPoint(s->dst, NULL, s->c2[i].x, s->c2[i].y,
                                             s->c1[i].x, s->c1[i].y,
                                             s->p[i].x, s->p[i].y);
        else if (s->type[i] == SEG_QUAD)
            CGPathAddQuadCurveToPoint(s->dst, NULL, s->c1[i].x, s->c1[i].y,
                                               s->p[i].x, s->p[i].y);
        else
            CGPathAddLineToPoint(s->dst, NULL, s->p[i].x, s->p[i].y);
    }
    CGPathCloseSubpath(s->dst);
    s->nseg = 0;
}

static void collect(void *info, const CGPathElement *e) {
    Sub *s = (Sub *)info;
    const CGPoint *pts = e->points;
    switch (e->type) {
    case kCGPathElementMoveToPoint:
        flushSub(s);
        s->p[0] = pts[0];
        break;
    case kCGPathElementAddLineToPoint:
        if (s->nseg < MAXSEG) {
            s->type[s->nseg] = SEG_LINE;
            s->nseg++;
            s->p[s->nseg] = pts[0];
        }
        break;
    case kCGPathElementAddQuadCurveToPoint:
        if (s->nseg < MAXSEG) {
            s->type[s->nseg] = SEG_QUAD;
            s->c1[s->nseg] = pts[0];
            s->nseg++;
            s->p[s->nseg] = pts[1];
        }
        break;
    case kCGPathElementAddCurveToPoint:
        if (s->nseg < MAXSEG) {
            s->type[s->nseg] = SEG_CUBIC;
            s->c1[s->nseg] = pts[0];
            s->c2[s->nseg] = pts[1];
            s->nseg++;
            s->p[s->nseg] = pts[2];
        }
        break;
    case kCGPathElementCloseSubpath:
        flushSub(s);
        break;
    }
}

static CGMutablePathRef reversedPath(CGPathRef src) {
    CGMutablePathRef dst = CGPathCreateMutable();
    Sub *s = calloc(1, sizeof(Sub));
    s->dst = dst;
    CGPathApply(src, s, collect);
    flushSub(s);
    free(s);
    return dst;
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: gen-rime-pdf out.pdf [#bg]\n"); return 2; }
    NSString *dest = @(argv[1]);
    CGFloat bg[3];
    hex2comps(argc > 2 ? @(argv[2]) : @"#344dbe", bg);

    const CGFloat W = 16.0, H = 16.0, RADIUS = 4.5;

    CGRect mediaBox = CGRectMake(0, 0, W, H);
    NSURL *url = [NSURL fileURLWithPath:dest];
    CGContextRef ctx = CGPDFContextCreateWithURL((__bridge CFURLRef)url, &mediaBox, NULL);
    if (!ctx) { fprintf(stderr, "FAIL: 无法创建 %s\n", dest.UTF8String); return 1; }
    CGContextBeginPage(ctx, &mediaBox);
    CGContextSetRGBFillColor(ctx, bg[0], bg[1], bg[2], 1.0);

    UniChar ch = 0x8861;                              // 衡
    CGGlyph glyph = 0;
    CGFloat fontSize = 12.0;
    CTFontRef font = CTFontCreateWithName(CFSTR("PingFangSC-Semibold"), fontSize, NULL);
    CTFontGetGlyphsForCharacters(font, &ch, &glyph, 1);
    CGRect ink = CTFontGetBoundingRectsForGlyphs(font, kCTFontOrientationHorizontal, &glyph, NULL, 1);
    fontSize = fontSize * (10.6 / ink.size.height);
    CFRelease(font);
    font = CTFontCreateWithName(CFSTR("PingFangSC-Semibold"), fontSize, NULL);
    ink = CTFontGetBoundingRectsForGlyphs(font, kCTFontOrientationHorizontal, &glyph, NULL, 1);

    CGPathRef rawGlyph = CTFontCreatePathForGlyph(font, glyph, NULL);
    if (!rawGlyph) { fprintf(stderr, "FAIL: 取不到字形路径\n"); return 1; }

    CGFloat tx = (W - ink.size.width) / 2.0 - ink.origin.x;
    CGFloat ty = (H - ink.size.height) / 2.0 - ink.origin.y;

    // 徽章（正绕向）+ 字形（反绕向）合并成一条路径，一次 nonzero 填充 → 字是洞
    CGAffineTransform place = CGAffineTransformMakeTranslation(tx, ty);

    CGContextBeginPath(ctx);
    CGPathRef badge = CGPathCreateWithRoundedRect(CGRectMake(0, 0, W, H), RADIUS, RADIUS, NULL);
    CGContextAddPath(ctx, badge);
    CGPathRelease(badge);

    CGMutablePathRef rev = reversedPath(rawGlyph);
    CGMutablePathRef placed = CGPathCreateMutable();
    CGPathAddPath(placed, &place, rev);
    CGContextAddPath(ctx, placed);
    CGPathRelease(placed);
    CGPathRelease(rev);

    CGContextFillPath(ctx);

    CGPathRelease(rawGlyph);
    CFRelease(font);
    CGContextEndPage(ctx);
    CFRelease(ctx);

    printf("wrote %s (%lld bytes, %gx%g pt, 圆角 %.1f, 徽章=%s, 字=衡[镂空], 字号 %.2f, 墨迹 %.2fx%.2f, 位置 (%.2f,%.2f))\n",
           dest.UTF8String, (long long)[[NSFileManager defaultManager]
              attributesOfItemAtPath:dest error:nil].fileSize, W, H, RADIUS,
           (argc > 2 ? argv[2] : "#344dbe"), fontSize, ink.size.width, ink.size.height, tx, ty);
    return 0;
}