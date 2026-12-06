// A reference for StarFive's closed GPU stack (Imagination DDK 1.19 under Mesa's EGL): render
// offscreen through EGL's surfaceless platform and GLES 3, read the pixels back, and write them
// as a PPM. Run on a real VisionFive 2 and in the emulator, the two files must match.
//   1. glClear to (0.1, 0.2, 0.3)
//   2. a triangle with red, green and blue corners
// Builds without the EGL/GLES development packages (StarFive's image has none):
//   cc -O2 -o gles-tri gles-tri.c /usr/lib/riscv64-linux-gnu/libEGL.so.1 /usr/lib/libGLESv2.so.2
//   ./gles-tri out.ppm
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef void *EGLDisplay, *EGLConfig, *EGLContext, *EGLSurface;
typedef int32_t EGLint;
typedef unsigned EGLBoolean, EGLenum;
typedef intptr_t EGLAttrib;
EGLDisplay eglGetPlatformDisplay(EGLenum, void *, const EGLAttrib *);
EGLBoolean eglInitialize(EGLDisplay, EGLint *, EGLint *);
EGLBoolean eglBindAPI(EGLenum);
EGLBoolean eglChooseConfig(EGLDisplay, const EGLint *, EGLConfig *, EGLint, EGLint *);
EGLContext eglCreateContext(EGLDisplay, EGLConfig, EGLContext, const EGLint *);
EGLBoolean eglMakeCurrent(EGLDisplay, EGLSurface, EGLSurface, EGLContext);
EGLint eglGetError(void);
const char *eglQueryString(EGLDisplay, EGLint);
#define EGL_PLATFORM_SURFACELESS_MESA 0x31DD
#define EGL_NONE 0x3038
#define EGL_RENDERABLE_TYPE 0x3040
#define EGL_OPENGL_ES3_BIT 0x40
#define EGL_SURFACE_TYPE 0x3033
#define EGL_CONTEXT_MAJOR_VERSION 0x3098
#define EGL_OPENGL_ES_API 0x30A0
#define EGL_VENDOR 0x3053
#define EGL_VERSION 0x3054

typedef unsigned GLenum, GLuint, GLbitfield;
typedef int GLint, GLsizei;
typedef float GLfloat;
typedef unsigned char GLubyte, GLboolean;
const GLubyte *glGetString(GLenum);
void glGenFramebuffers(GLsizei, GLuint *);
void glBindFramebuffer(GLenum, GLuint);
void glGenRenderbuffers(GLsizei, GLuint *);
void glBindRenderbuffer(GLenum, GLuint);
void glRenderbufferStorage(GLenum, GLenum, GLsizei, GLsizei);
void glFramebufferRenderbuffer(GLenum, GLenum, GLenum, GLuint);
GLenum glCheckFramebufferStatus(GLenum);
void glViewport(GLint, GLint, GLsizei, GLsizei);
void glClearColor(GLfloat, GLfloat, GLfloat, GLfloat);
void glClear(GLbitfield);
GLuint glCreateShader(GLenum);
void glShaderSource(GLuint, GLsizei, const char *const *, const GLint *);
void glCompileShader(GLuint);
void glGetShaderiv(GLuint, GLenum, GLint *);
void glGetShaderInfoLog(GLuint, GLsizei, GLsizei *, char *);
GLuint glCreateProgram(void);
void glAttachShader(GLuint, GLuint);
void glLinkProgram(GLuint);
void glGetProgramiv(GLuint, GLenum, GLint *);
void glUseProgram(GLuint);
void glVertexAttribPointer(GLuint, GLint, GLenum, GLboolean, GLsizei, const void *);
void glEnableVertexAttribArray(GLuint);
void glDrawArrays(GLenum, GLint, GLsizei);
void glReadPixels(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void *);
void glFinish(void);
GLenum glGetError(void);
#define GL_VENDOR 0x1F00
#define GL_RENDERER 0x1F01
#define GL_VERSION 0x1F02
#define GL_FRAMEBUFFER 0x8D40
#define GL_RENDERBUFFER 0x8D41
#define GL_RGBA8 0x8058
#define GL_COLOR_ATTACHMENT0 0x8CE0
#define GL_FRAMEBUFFER_COMPLETE 0x8CD5
#define GL_FRAGMENT_SHADER 0x8B30
#define GL_VERTEX_SHADER 0x8B31
#define GL_COMPILE_STATUS 0x8B81
#define GL_LINK_STATUS 0x8B82
#define GL_COLOR_BUFFER_BIT 0x4000
#define GL_TRIANGLES 4
#define GL_FLOAT 0x1406
#define GL_RGBA 0x1908
#define GL_UNSIGNED_BYTE 0x1401

#define W 64
#define H 64

static void die(const char *what) {
    fprintf(stderr, "FAIL %s (EGL %#x, GL %#x)\n", what, eglGetError(), glGetError());
    exit(1);
}

static GLuint shader(GLenum type, const char *src) {
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[512] = "";
        glGetShaderInfoLog(s, sizeof log, NULL, log);
        fprintf(stderr, "shader: %s\n", log);
        die("compile");
    }
    return s;
}

static uint32_t fnv(const uint8_t *p, size_t n) {
    uint32_t h = 2166136261u;
    while (n--) h = (h ^ *p++) * 16777619u;
    return h;
}

static void dump(const char *tag, const uint8_t *px) {
    // FNV-1a of the RGBA pixels, and a few probes (GL's origin is bottom left)
    printf("%s fnv=%08x", tag, fnv(px, W * H * 4));
    static const int probe[][2] = {{0, 0}, {32, 32}, {32, 50}, {14, 10}, {50, 10}, {63, 63}};
    for (unsigned i = 0; i < sizeof probe / sizeof probe[0]; i++) {
        const uint8_t *p = px + 4 * (probe[i][1] * W + probe[i][0]);
        printf(" (%d,%d)=%02x%02x%02x%02x", probe[i][0], probe[i][1], p[0], p[1], p[2], p[3]);
    }
    printf("\n");
}

int main(int argc, char **argv) {
    EGLDisplay dpy = eglGetPlatformDisplay(EGL_PLATFORM_SURFACELESS_MESA, NULL, NULL);
    EGLint major, minor;
    if (!dpy || !eglInitialize(dpy, &major, &minor)) die("eglInitialize");
    eglBindAPI(EGL_OPENGL_ES_API);
    EGLint cattr[] = {EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT, EGL_SURFACE_TYPE, 0, EGL_NONE};
    EGLConfig cfg;
    EGLint n = 0;
    if (!eglChooseConfig(dpy, cattr, &cfg, 1, &n) || n < 1) die("eglChooseConfig");
    EGLint xattr[] = {EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE};
    EGLContext ctx = eglCreateContext(dpy, cfg, NULL, xattr);
    if (!ctx || !eglMakeCurrent(dpy, NULL, NULL, ctx)) die("context");
    printf("EGL %d.%d %s | GL_VENDOR %s | GL_RENDERER %s | GL_VERSION %s\n", major, minor,
           eglQueryString(dpy, EGL_VENDOR), glGetString(GL_VENDOR), glGetString(GL_RENDERER),
           glGetString(GL_VERSION));

    GLuint fb, rb;
    glGenFramebuffers(1, &fb);
    glBindFramebuffer(GL_FRAMEBUFFER, fb);
    glGenRenderbuffers(1, &rb);
    glBindRenderbuffer(GL_RENDERBUFFER, rb);
    glRenderbufferStorage(GL_RENDERBUFFER, GL_RGBA8, W, H);
    glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, rb);
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) die("framebuffer");
    glViewport(0, 0, W, H);

    static uint8_t px[W * H * 4];
    glClearColor(0.1f, 0.2f, 0.3f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, px);
    dump("CLEAR", px);

    const char *vs = "#version 300 es\n"
                     "layout(location=0) in vec2 pos; layout(location=1) in vec3 col;\n"
                     "out vec3 v; void main() { v = col; gl_Position = vec4(pos, 0.0, 1.0); }\n";
    const char *fs = "#version 300 es\nprecision mediump float;\n"
                     "in vec3 v; out vec4 o; void main() { o = vec4(v, 1.0); }\n";
    GLuint prog = glCreateProgram();
    glAttachShader(prog, shader(GL_VERTEX_SHADER, vs));
    glAttachShader(prog, shader(GL_FRAGMENT_SHADER, fs));
    glLinkProgram(prog);
    GLint ok = 0;
    glGetProgramiv(prog, GL_LINK_STATUS, &ok);
    if (!ok) die("link");
    glUseProgram(prog);
    static const GLfloat pos[] = {-0.8f, -0.8f, 0.8f, -0.8f, 0.0f, 0.8f};
    static const GLfloat col[] = {1, 0, 0, 0, 1, 0, 0, 0, 1};
    glVertexAttribPointer(0, 2, GL_FLOAT, 0, 0, pos);
    glVertexAttribPointer(1, 3, GL_FLOAT, 0, 0, col);
    glEnableVertexAttribArray(0);
    glEnableVertexAttribArray(1);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    glFinish();
    glReadPixels(0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, px);
    dump("TRI", px);
    if (glGetError()) die("draw");

    if (argc > 1) {
        FILE *f = fopen(argv[1], "wb");
        if (!f) die("open output");
        fprintf(f, "P6\n%d %d\n255\n", W, H);
        for (int y = H - 1; y >= 0; y--)
            for (int x = 0; x < W; x++) fwrite(px + 4 * (y * W + x), 1, 3, f);
        fclose(f);
    }
    printf("GLES_TRI_DONE\n");
    return 0;
}
