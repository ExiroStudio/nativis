#ifndef NATIVISITEM_H
#define NATIVISITEM_H

#include <QQuickItem>
#include <QThread>
#include <QAtomicInteger>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <QtGlobal>
#include <QDebug>
#include <QDateTime>

#define NATIVIS_PROTOCOL_VERSION 4
#define NATIVIS_FORMAT_RGBA8888  1
#define NATIVIS_FORMAT_NV12      2
#define NATIVIS_FORMAT_P010      3

#define NATIVIS_FRAME_VIEW_ABI_VERSION        1
#define NATIVIS_MAX_PLANES                    4
#define NATIVIS_FRAME_STATUS_READY            1
#define NATIVIS_FRAME_STATUS_NOT_READY        2
#define NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT 3
#define NATIVIS_FRAME_STATUS_INVALID_ARGS     4

struct NativisPlaneView {
    const uint8_t* data;
    size_t         len;
    uint32_t       stride;
    uint32_t       width;
    uint32_t       height;
    uint32_t       _pad;
};

struct NativisFrameView {
    uint32_t         struct_size;
    uint32_t         abi_version;
    uint32_t         status;
    uint32_t         format;
    uint32_t         width;
    uint32_t         height;
    uint64_t         frame_id;
    uint64_t         epoch;
    uint32_t         plane_count;
    uint32_t         _reserved;
    NativisPlaneView planes[NATIVIS_MAX_PLANES];
};

extern "C" {
    uint32_t nativis_version();
    void*    nativis_create();
    void     nativis_destroy(void* ctx);
    uint32_t nativis_acquire_frame(void* ctx, uint32_t force_rgba, NativisFrameView* out_view);
    void     nativis_end_frame(void* ctx);
    uint64_t nativis_get_epoch(void* ctx);
    uint64_t nativis_wait_frame(void* ctx, uint64_t last_seen_id, uint32_t timeout_ms);
    void     nativis_wake(void* ctx);
    void     nativis_resume_wait(void* ctx);
}

class QSGTexture;
class QQuickWindow;

class NativisItem : public QQuickItem
{
    Q_OBJECT
public:
    explicit NativisItem(QQuickItem *parent = nullptr);
    ~NativisItem() override;

protected:
    QSGNode *updatePaintNode(QSGNode *oldNode, UpdatePaintNodeData *) override;
    void itemChange(ItemChange change, const ItemChangeData &value) override;
    void releaseResources() override;

private:
    enum class ActiveNodeKind {
        None,
        Placeholder,
        Nv12,
        Rgba
    };

    void scheduleOrDeleteTextures(QQuickWindow *win);
    QSGNode *ensureOpaquePlaceholderNode(QSGNode *oldNode, const QRectF &rect);

    void* m_runtimeCtx = nullptr;
    QThread* m_watcherThread = nullptr;
    QQuickWindow* m_attachedWindow = nullptr;
    std::atomic<bool> m_watcherRunning{false};

    // Persistent NV12 GPU Textures
    uint32_t       m_yTex = 0;
    uint32_t       m_uvTex = 0;
    QSGTexture*    m_yQSG = nullptr;
    QSGTexture*    m_uvQSG = nullptr;
    int            m_nv12W = 0;
    int            m_nv12H = 0;
    ActiveNodeKind m_activeNodeKind = ActiveNodeKind::None;

    // Persistent RGBA GPU Texture (fallback)
    uint32_t    m_rgbaTex = 0;
    QSGTexture* m_rgbaQSG = nullptr;
    int         m_rgbaW = 0;
    int         m_rgbaH = 0;

    // Frame-id / epoch / geometry gating
    uint64_t    m_lastUploadedFrameId = UINT64_MAX;
    uint64_t    m_lastUploadedEpoch = 0;
    qreal       m_lastRectW = 0;
    qreal       m_lastRectH = 0;
};

#endif // NATIVISITEM_H
