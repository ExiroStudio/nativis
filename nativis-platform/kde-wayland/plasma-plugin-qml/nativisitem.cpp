#include "nativisitem.h"
#include <QSGSimpleTextureNode>
#include <QSGSimpleRectNode>
#include <QQuickWindow>
#include <QColor>
#include <QImage>
#include <QDebug>
#include <QDateTime>
#include <QElapsedTimer>
#include <QOpenGLContext>
#include <QOpenGLFunctions>
#include <QSGGeometryNode>
#include <QSGGeometry>
#include <QSGMaterial>
#include <QSGMaterialShader>
#include <QRunnable>
#include <QtQuick/qsgtexture_platform.h>
#include <climits>

static_assert(sizeof(NativisPlaneView) == 32, "NativisPlaneView ABI size mismatch");
static_assert(sizeof(NativisFrameView) == 176, "NativisFrameView ABI size mismatch");
static_assert(offsetof(NativisFrameView, status) == 8, "NativisFrameView::status offset mismatch");
static_assert(offsetof(NativisFrameView, frame_id) == 24, "NativisFrameView::frame_id offset mismatch");
static_assert(offsetof(NativisFrameView, planes) == 48, "NativisFrameView::planes offset mismatch");

// ───────────────────────────────────────────────────────────────────────────
// Nv12Material + Nv12Shader (Qt6 RHI / QSGMaterialShader)
// ───────────────────────────────────────────────────────────────────────────

class Nv12Material;

class Nv12Shader : public QSGMaterialShader
{
public:
    Nv12Shader() {
        setShaderFileName(VertexStage, QStringLiteral(":/shaders/nv12.vert.qsb"));
        setShaderFileName(FragmentStage, QStringLiteral(":/shaders/nv12.frag.qsb"));
    }

    bool updateUniformData(RenderState &state, QSGMaterial *, QSGMaterial *) override {
        QByteArray *buf = state.uniformData();
        if (state.isMatrixDirty()) {
            const QMatrix4x4 m = state.combinedMatrix();
            memcpy(buf->data(), m.constData(), 64);
        }
        if (state.isOpacityDirty()) {
            const float opacity = state.opacity();
            memcpy(buf->data() + 64, &opacity, 4);
        }
        return true;
    }

    void updateSampledImage(RenderState &, int binding, QSGTexture **texture,
                            QSGMaterial *newMaterial, QSGMaterial *) override;
};

class Nv12Material : public QSGMaterial
{
public:
    Nv12Material() {
        setFlag(Blending, false);
    }

    QSGMaterialType *type() const override {
        static QSGMaterialType theType;
        return &theType;
    }

    QSGMaterialShader *createShader(QSGRendererInterface::RenderMode) const override {
        return new Nv12Shader;
    }

    QSGTexture *yTexture  = nullptr;
    QSGTexture *uvTexture = nullptr;
};

void Nv12Shader::updateSampledImage(RenderState &, int binding, QSGTexture **texture,
                                    QSGMaterial *newMaterial, QSGMaterial *)
{
    auto *mat = static_cast<Nv12Material *>(newMaterial);
    if (binding == 1) {
        *texture = mat->yTexture;
    } else if (binding == 2) {
        *texture = mat->uvTexture;
    }
}

// ───────────────────────────────────────────────────────────────────────────
// NativisItem
// ───────────────────────────────────────────────────────────────────────────

class TextureCleanupJob : public QRunnable
{
public:
    TextureCleanupJob(GLuint yTex, GLuint uvTex, GLuint rgbaTex, QSGTexture* t1, QSGTexture* t2, QSGTexture* t3)
        : m_y(yTex), m_uv(uvTex), m_rgba(rgbaTex), m_t1(t1), m_t2(t2), m_t3(t3) {}

    void run() override {
        QOpenGLContext *glCtx = QOpenGLContext::currentContext();
        if (glCtx) {
            QOpenGLFunctions *f = glCtx->functions();
            if (m_y)    f->glDeleteTextures(1, &m_y);
            if (m_uv)   f->glDeleteTextures(1, &m_uv);
            if (m_rgba) f->glDeleteTextures(1, &m_rgba);
        }
        delete m_t1;
        delete m_t2;
        delete m_t3;
    }
private:
    GLuint m_y = 0;
    GLuint m_uv = 0;
    GLuint m_rgba = 0;
    QSGTexture *m_t1 = nullptr;
    QSGTexture *m_t2 = nullptr;
    QSGTexture *m_t3 = nullptr;
};

NativisItem::NativisItem(QQuickItem *parent)
    : QQuickItem(parent)
{
    setFlag(ItemHasContents, true);
    m_runtimeCtx = nativis_create();
    const uint32_t abiVer = nativis_version();
    qDebug() << "Nativis Wayland Runtime Initialized. ABI Version:" << abiVer;
    if (abiVer != NATIVIS_PROTOCOL_VERSION) {
        qWarning() << "Nativis ABI version mismatch! Expected" << NATIVIS_PROTOCOL_VERSION << "got" << abiVer;
    }
}

void NativisItem::scheduleOrDeleteTextures(QQuickWindow *win)
{
    if (!m_yTex && !m_uvTex && !m_rgbaTex && !m_yQSG && !m_uvQSG && !m_rgbaQSG) {
        return;
    }
    if (win) {
        win->scheduleRenderJob(
            new TextureCleanupJob(m_yTex, m_uvTex, m_rgbaTex, m_yQSG, m_uvQSG, m_rgbaQSG),
            QQuickWindow::BeforeSynchronizingStage
        );
    } else {
        QOpenGLContext *glCtx = QOpenGLContext::currentContext();
        if (glCtx) {
            QOpenGLFunctions *f = glCtx->functions();
            if (m_yTex)    f->glDeleteTextures(1, &m_yTex);
            if (m_uvTex)   f->glDeleteTextures(1, &m_uvTex);
            if (m_rgbaTex) f->glDeleteTextures(1, &m_rgbaTex);
            delete m_yQSG;
            delete m_uvQSG;
            delete m_rgbaQSG;
        }
        // If neither win nor current OpenGL context exists, do not delete QSGTexture on GUI thread.
    }
    m_yTex = 0;
    m_uvTex = 0;
    m_rgbaTex = 0;
    m_yQSG = nullptr;
    m_uvQSG = nullptr;
    m_rgbaQSG = nullptr;
    m_nv12W = 0;
    m_nv12H = 0;
    m_rgbaW = 0;
    m_rgbaH = 0;
    m_activeNodeKind = ActiveNodeKind::None;
    m_lastUploadedFrameId = UINT64_MAX;
    m_lastUploadedEpoch = 0;
    m_lastRectW = 0;
    m_lastRectH = 0;
}

QSGNode *NativisItem::ensureOpaquePlaceholderNode(QSGNode *oldNode, const QRectF &rect)
{
    QSGSimpleRectNode *rectNode = nullptr;
    if (oldNode && m_activeNodeKind == ActiveNodeKind::Placeholder) {
        rectNode = static_cast<QSGSimpleRectNode *>(oldNode);
        if (rect != rectNode->rect()) {
            rectNode->setRect(rect);
        }
        return rectNode;
    }
    delete oldNode;
    rectNode = new QSGSimpleRectNode(rect, QColor(0, 0, 0, 255));
    m_activeNodeKind = ActiveNodeKind::Placeholder;
    m_lastRectW = rect.width();
    m_lastRectH = rect.height();
    return rectNode;
}

void NativisItem::releaseResources()
{
    scheduleOrDeleteTextures(window() ? window() : m_attachedWindow);
}

NativisItem::~NativisItem()
{
    if (m_watcherThread) {
        m_watcherRunning.store(false, std::memory_order_seq_cst);
        if (m_runtimeCtx) {
            nativis_wake(m_runtimeCtx);
        }
        while (m_watcherThread->isRunning()) {
            if (m_watcherThread->wait(50)) {
                break;
            }
            if (m_runtimeCtx) {
                nativis_wake(m_runtimeCtx);
            }
        }
        delete m_watcherThread;
        m_watcherThread = nullptr;
    }

    scheduleOrDeleteTextures(window() ? window() : m_attachedWindow);
    m_attachedWindow = nullptr;

    if (m_runtimeCtx) {
        nativis_destroy(m_runtimeCtx);
        m_runtimeCtx = nullptr;
    }
}

void NativisItem::itemChange(ItemChange change, const ItemChangeData &value)
{
    if (change == ItemSceneChange) {
        if (m_watcherThread) {
            m_watcherRunning.store(false, std::memory_order_seq_cst);
            if (m_runtimeCtx) {
                nativis_wake(m_runtimeCtx);
            }
            while (m_watcherThread->isRunning()) {
                if (m_watcherThread->wait(50)) {
                    break;
                }
                if (m_runtimeCtx) {
                    nativis_wake(m_runtimeCtx);
                }
            }
            delete m_watcherThread;
            m_watcherThread = nullptr;
        }

        if (m_attachedWindow && m_attachedWindow != value.window) {
            scheduleOrDeleteTextures(m_attachedWindow);
        }
        m_attachedWindow = value.window;

        if (value.window) {
            if (m_runtimeCtx) {
                nativis_resume_wait(m_runtimeCtx);
            }
            m_watcherRunning.store(true, std::memory_order_seq_cst);
            m_watcherThread = QThread::create([this]() {
                quint64 lastSeen = 0;
                quint64 lastEpoch = 0;
                while (m_watcherRunning.load(std::memory_order_seq_cst)) {
                    void* ctx = m_runtimeCtx;
                    if (!ctx) break;
                    quint64 current = nativis_wait_frame(ctx, lastSeen, 1000);
                    quint64 epoch = nativis_get_epoch(ctx);
                    if (!m_watcherRunning.load(std::memory_order_seq_cst)) {
                        break;
                    }
                    if (current != 0 && (current != lastSeen || (epoch != 0 && epoch != lastEpoch))) {
                        lastSeen = current;
                        if (epoch != 0) lastEpoch = epoch;
                        QMetaObject::invokeMethod(this, &QQuickItem::update, Qt::QueuedConnection);
                    }
                }
            });
            m_watcherThread->start();
        }
    }
    QQuickItem::itemChange(change, value);
}

QSGNode *NativisItem::updatePaintNode(QSGNode *oldNode, UpdatePaintNodeData *)
{
    static const bool forceRgba = qEnvironmentVariableIntValue("NATIVIS_DEBUG_FORCE_RGBA") != 0;
    static const bool timingDebug = qEnvironmentVariableIntValue("NATIVIS_DEBUG_FRAME_TIMING") != 0;

    QElapsedTimer timingTimer;
    if (timingDebug) {
        timingTimer.start();
    }

    int w = qMax(1, static_cast<int>(width()));
    int h = qMax(1, static_cast<int>(height()));

    QQuickWindow *win = window();
    if (!win) {
        return oldNode;
    }

    auto resolveTargetRect = [&](int fallbackW, int fallbackH) -> QRectF {
        QRectF rect = boundingRect();
        if (rect.width() <= 1.0 || rect.height() <= 1.0) {
            if (parentItem() && parentItem()->width() > 1.0)
                rect = QRectF(0, 0, parentItem()->width(), parentItem()->height());
            else if (win->width() > 1)
                rect = QRectF(0, 0, win->width(), win->height());
            else
                rect = QRectF(0, 0, fallbackW, fallbackH);
        }
        return rect;
    };

    const QRectF currentRect = resolveTargetRect(w, h);
    auto keepLastOrPlaceholder = [&]() -> QSGNode * {
        if (oldNode && (m_activeNodeKind == ActiveNodeKind::Nv12 || m_activeNodeKind == ActiveNodeKind::Rgba)) {
            return oldNode;
        }
        return ensureOpaquePlaceholderNode(oldNode, currentRect);
    };

    static constexpr qint64 WARN_INTERVAL_MS = 5000;
    auto warnRateLimited = [](qint64 &lastWarnMs, const char *contextMsg) {
        const qint64 now = QDateTime::currentMSecsSinceEpoch();
        if (now - lastWarnMs >= WARN_INTERVAL_MS) {
            qWarning() << "NativisItem:" << contextMsg;
            lastWarnMs = now;
        }
    };

    NativisFrameView view{};
    view.struct_size = static_cast<uint32_t>(sizeof(NativisFrameView));
    view.abi_version = NATIVIS_FRAME_VIEW_ABI_VERSION;
    const uint32_t acquireStatus = nativis_acquire_frame(m_runtimeCtx, forceRgba ? 1u : 0u, &view);

    struct NativisFrameGuard {
        void *ctx;
        ~NativisFrameGuard() {
            if (ctx) nativis_end_frame(ctx);
        }
    } frameGuard{m_runtimeCtx};

    if (acquireStatus != NATIVIS_FRAME_STATUS_READY) {
        if (acquireStatus == NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT) {
            static qint64 lastUnsupWarnMs = 0;
            warnRateLimited(lastUnsupWarnMs, "unsupported SHM pixel format; retaining previous frame");
        } else if (acquireStatus == NATIVIS_FRAME_STATUS_INVALID_ARGS) {
            static qint64 lastAbiWarnMs = 0;
            warnRateLimited(lastAbiWarnMs, "nativis_acquire_frame returned INVALID_ARGS (ABI/context mismatch)");
        }
        return keepLastOrPlaceholder();
    }

    const uint64_t currentFrameId = view.frame_id;
    const uint64_t currentEpoch = view.epoch;

    if (oldNode != nullptr
        && (m_activeNodeKind == ActiveNodeKind::Nv12 || m_activeNodeKind == ActiveNodeKind::Rgba)
        && currentFrameId == m_lastUploadedFrameId
        && currentEpoch == m_lastUploadedEpoch) {
        if (currentRect.width() != m_lastRectW || currentRect.height() != m_lastRectH) {
            if (m_activeNodeKind == ActiveNodeKind::Nv12) {
                auto *geoNode = static_cast<QSGGeometryNode *>(oldNode);
                QSGGeometry::updateTexturedRectGeometry(geoNode->geometry(), currentRect, QRectF(0, 0, 1, 1));
                geoNode->markDirty(QSGNode::DirtyGeometry);
            } else {
                auto *texNode = static_cast<QSGSimpleTextureNode *>(oldNode);
                texNode->setRect(currentRect);
            }
            m_lastRectW = currentRect.width();
            m_lastRectH = currentRect.height();
        }
        return oldNode;
    }

    QOpenGLContext *glCtx = QOpenGLContext::currentContext();
    if (!glCtx) {
        static qint64 lastNoGlWarnMs = 0;
        warnRateLimited(lastNoGlWarnMs, "QOpenGLContext::currentContext() is null; skipping GPU upload");
        return keepLastOrPlaceholder();
    }
    QOpenGLFunctions *f = glCtx->functions();

    struct ExternalGlGuard {
        QOpenGLFunctions *f;
        QQuickWindow *win;
        GLint prevActiveTex = GL_TEXTURE0;
        GLint prevTex = 0;

        ExternalGlGuard(QOpenGLFunctions *funcs, QQuickWindow *w) : f(funcs), win(w) {
            f->glGetIntegerv(GL_ACTIVE_TEXTURE, &prevActiveTex);
            f->glActiveTexture(GL_TEXTURE0);
            f->glGetIntegerv(GL_TEXTURE_BINDING_2D, &prevTex);
            win->beginExternalCommands();
        }
        ~ExternalGlGuard() {
            f->glActiveTexture(GL_TEXTURE0);
            f->glBindTexture(GL_TEXTURE_2D, prevTex);
            f->glActiveTexture(prevActiveTex);
            win->endExternalCommands();
        }
    } glGuard(f, win);

    // ── NV12 path (GPU hardware shader conversion) ─────────────────────────
    if (view.format == NATIVIS_FORMAT_NV12) {
        static qint64 lastNv12WarnMs = 0;
        if (view.plane_count < 2) {
            warnRateLimited(lastNv12WarnMs, "NV12 frame reported fewer than 2 planes; skipping upload");
            return keepLastOrPlaceholder();
        }

        const NativisPlaneView &yPlane = view.planes[0];
        const NativisPlaneView &uvPlane = view.planes[1];

        if (!yPlane.data || !uvPlane.data
            || yPlane.width == 0 || yPlane.height == 0
            || uvPlane.width == 0 || uvPlane.height == 0
            || yPlane.width > static_cast<uint32_t>(INT_MAX)
            || yPlane.height > static_cast<uint32_t>(INT_MAX)
            || uvPlane.width > static_cast<uint32_t>(INT_MAX)
            || uvPlane.height > static_cast<uint32_t>(INT_MAX)
            || yPlane.stride > static_cast<uint32_t>(INT_MAX)
            || (uvPlane.stride / 2) > static_cast<uint32_t>(INT_MAX)) {
            warnRateLimited(lastNv12WarnMs, "NV12 plane dimensions/pointers invalid; skipping upload");
            return keepLastOrPlaceholder();
        }

        const size_t yRequired = static_cast<size_t>(yPlane.stride) * static_cast<size_t>(yPlane.height);
        const size_t uvRequired = static_cast<size_t>(uvPlane.stride) * static_cast<size_t>(uvPlane.height);
        if (yPlane.stride < yPlane.width
            || yPlane.len < yRequired
            || (uvPlane.stride % 2) != 0
            || (uvPlane.stride / 2) < uvPlane.width
            || uvPlane.len < uvRequired) {
            warnRateLimited(lastNv12WarnMs, "NV12 plane stride/length invariant failed; skipping upload");
            return keepLastOrPlaceholder();
        }

        const int realW = static_cast<int>(yPlane.width);
        const int realH = static_cast<int>(yPlane.height);
        const int uvWidth = static_cast<int>(uvPlane.width);
        const int uvHeight = static_cast<int>(uvPlane.height);
        const GLint yRowLen = (yPlane.stride == yPlane.width) ? 0 : static_cast<GLint>(yPlane.stride);
        const GLint uvRowLen = (uvPlane.stride == uvPlane.width * 2) ? 0 : static_cast<GLint>(uvPlane.stride / 2);

        const bool needsRealloc = (m_yTex == 0) || (realW != m_nv12W) || (realH != m_nv12H);

        if (needsRealloc) {
            if (m_yTex)  f->glDeleteTextures(1, &m_yTex);
            if (m_uvTex) f->glDeleteTextures(1, &m_uvTex);
            delete m_yQSG;
            delete m_uvQSG;

            // Y texture (GL_R8, full resolution)
            f->glGenTextures(1, &m_yTex);
            f->glBindTexture(GL_TEXTURE_2D, m_yTex);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            f->glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            f->glPixelStorei(GL_UNPACK_ROW_LENGTH, yRowLen);
            f->glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, realW, realH, 0,
                            GL_RED, GL_UNSIGNED_BYTE, yPlane.data);

            // UV texture (GL_RG8, half resolution)
            f->glGenTextures(1, &m_uvTex);
            f->glBindTexture(GL_TEXTURE_2D, m_uvTex);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            f->glPixelStorei(GL_UNPACK_ROW_LENGTH, uvRowLen);
            f->glTexImage2D(GL_TEXTURE_2D, 0, GL_RG8, uvWidth, uvHeight, 0,
                            GL_RG, GL_UNSIGNED_BYTE, uvPlane.data);

            f->glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
            f->glPixelStorei(GL_UNPACK_ALIGNMENT, 4);

            m_yQSG = QNativeInterface::QSGOpenGLTexture::fromNative(m_yTex, win, QSize(realW, realH));
            m_uvQSG = QNativeInterface::QSGOpenGLTexture::fromNative(m_uvTex, win, QSize(uvWidth, uvHeight));

            m_nv12W = realW;
            m_nv12H = realH;
        } else {
            // Fast sub-image update directly into persistent textures
            f->glBindTexture(GL_TEXTURE_2D, m_yTex);
            f->glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            f->glPixelStorei(GL_UNPACK_ROW_LENGTH, yRowLen);
            f->glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, realW, realH,
                              GL_RED, GL_UNSIGNED_BYTE, yPlane.data);

            f->glBindTexture(GL_TEXTURE_2D, m_uvTex);
            f->glPixelStorei(GL_UNPACK_ROW_LENGTH, uvRowLen);
            f->glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, uvWidth, uvHeight,
                              GL_RG, GL_UNSIGNED_BYTE, uvPlane.data);

            f->glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
            f->glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
        }

        QSGGeometryNode *geoNode = nullptr;
        Nv12Material *material = nullptr;

        if (!oldNode || m_activeNodeKind != ActiveNodeKind::Nv12) {
            delete oldNode;
            geoNode = new QSGGeometryNode;
            auto *geometry = new QSGGeometry(QSGGeometry::defaultAttributes_TexturedPoint2D(), 4);
            geometry->setDrawingMode(QSGGeometry::DrawTriangleStrip);
            geoNode->setGeometry(geometry);
            geoNode->setFlag(QSGNode::OwnsGeometry);

            material = new Nv12Material;
            geoNode->setMaterial(material);
            geoNode->setFlag(QSGNode::OwnsMaterial);
        } else {
            geoNode = static_cast<QSGGeometryNode *>(oldNode);
            material = static_cast<Nv12Material *>(geoNode->material());
        }
        m_activeNodeKind = ActiveNodeKind::Nv12;

        material->yTexture  = m_yQSG;
        material->uvTexture = m_uvQSG;

        const QRectF rect = resolveTargetRect(realW, realH);
        QSGGeometry::updateTexturedRectGeometry(geoNode->geometry(), rect, QRectF(0, 0, 1, 1));
        geoNode->markDirty(QSGNode::DirtyGeometry | QSGNode::DirtyMaterial);

        m_lastUploadedFrameId = currentFrameId;
        m_lastUploadedEpoch = currentEpoch;
        m_lastRectW = rect.width();
        m_lastRectH = rect.height();

        if (timingDebug) {
            static qint64 lastLog = 0;
            static int frameCount = 0;
            frameCount++;
            qint64 now = QDateTime::currentMSecsSinceEpoch();
            if (now - lastLog >= 1000) {
                qDebug() << "[NATIVIS TIMING] frameId=" << currentFrameId
                         << "paintUs=" << timingTimer.nsecsElapsed() / 1000
                         << "format=NV12"
                         << "fps=" << frameCount;
                frameCount = 0;
                lastLog = now;
            }
        }

        return geoNode;
    }

    // ── RGBA path (image_backend or forced RGBA conversion) ────────────────
    if (view.format == NATIVIS_FORMAT_RGBA8888) {
        static qint64 lastRgbaWarnMs = 0;
        if (view.plane_count < 1) {
            warnRateLimited(lastRgbaWarnMs, "RGBA frame reported 0 planes; skipping upload");
            return keepLastOrPlaceholder();
        }

        const NativisPlaneView &rgbaPlane = view.planes[0];
        if (!rgbaPlane.data
            || rgbaPlane.width == 0 || rgbaPlane.height == 0
            || rgbaPlane.width > static_cast<uint32_t>(INT_MAX)
            || rgbaPlane.height > static_cast<uint32_t>(INT_MAX)
            || (rgbaPlane.stride / 4) > static_cast<uint32_t>(INT_MAX)) {
            warnRateLimited(lastRgbaWarnMs, "RGBA plane dimensions/pointer invalid; skipping upload");
            return keepLastOrPlaceholder();
        }

        const size_t minRowBytes = static_cast<size_t>(rgbaPlane.width) * 4;
        const size_t tightBytes = minRowBytes * static_cast<size_t>(rgbaPlane.height);
        const size_t strideBytes = static_cast<size_t>(rgbaPlane.stride) * static_cast<size_t>(rgbaPlane.height);
        if ((rgbaPlane.stride % 4) != 0
            || static_cast<size_t>(rgbaPlane.stride) < minRowBytes
            || rgbaPlane.len < tightBytes
            || rgbaPlane.len < strideBytes) {
            warnRateLimited(lastRgbaWarnMs, "RGBA plane stride/length invariant failed; skipping upload");
            return keepLastOrPlaceholder();
        }

        const int realW = static_cast<int>(rgbaPlane.width);
        const int realH = static_cast<int>(rgbaPlane.height);
        const GLint rgbaRowLen = (static_cast<size_t>(rgbaPlane.stride) == minRowBytes)
            ? 0
            : static_cast<GLint>(rgbaPlane.stride / 4);

        QSGSimpleTextureNode *node = nullptr;
        if (!oldNode || m_activeNodeKind != ActiveNodeKind::Rgba) {
            delete oldNode;
            node = new QSGSimpleTextureNode();
            node->setFiltering(QSGTexture::Linear);
        } else {
            node = static_cast<QSGSimpleTextureNode *>(oldNode);
        }
        m_activeNodeKind = ActiveNodeKind::Rgba;

        f->glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
        f->glPixelStorei(GL_UNPACK_ROW_LENGTH, rgbaRowLen);

        const bool needsNewTexture = (m_rgbaTex == 0) || (realW != m_rgbaW) || (realH != m_rgbaH);
        if (needsNewTexture) {
            if (m_rgbaTex) f->glDeleteTextures(1, &m_rgbaTex);
            delete m_rgbaQSG;

            f->glGenTextures(1, &m_rgbaTex);
            f->glBindTexture(GL_TEXTURE_2D, m_rgbaTex);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            f->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            f->glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, realW, realH, 0,
                            GL_RGBA, GL_UNSIGNED_BYTE, rgbaPlane.data);

            m_rgbaQSG = QNativeInterface::QSGOpenGLTexture::fromNative(
                m_rgbaTex, win, QSize(realW, realH), QQuickWindow::TextureHasAlphaChannel);
            m_rgbaW = realW;
            m_rgbaH = realH;

            node->setTexture(m_rgbaQSG);
            node->setOwnsTexture(false);
        } else {
            f->glBindTexture(GL_TEXTURE_2D, m_rgbaTex);
            f->glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, realW, realH,
                              GL_RGBA, GL_UNSIGNED_BYTE, rgbaPlane.data);
            if (node->texture() != m_rgbaQSG) {
                node->setTexture(m_rgbaQSG);
                node->setOwnsTexture(false);
            }
            node->markDirty(QSGNode::DirtyMaterial);
        }

        f->glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);

        const QRectF rect = resolveTargetRect(realW, realH);
        node->setRect(rect);

        m_lastUploadedFrameId = currentFrameId;
        m_lastUploadedEpoch = currentEpoch;
        m_lastRectW = rect.width();
        m_lastRectH = rect.height();

        if (timingDebug) {
            static qint64 lastLog = 0;
            static int frameCount = 0;
            frameCount++;
            qint64 now = QDateTime::currentMSecsSinceEpoch();
            if (now - lastLog >= 1000) {
                qDebug() << "[NATIVIS TIMING] frameId=" << currentFrameId
                         << "paintUs=" << timingTimer.nsecsElapsed() / 1000
                         << "format=RGBA"
                         << "fps=" << frameCount;
                frameCount = 0;
                lastLog = now;
            }
        }

        return node;
    }

    static qint64 lastUnknownFmtWarnMs = 0;
    warnRateLimited(lastUnknownFmtWarnMs, "unexpected frame format after READY status; retaining previous frame");
    return keepLastOrPlaceholder();
}
