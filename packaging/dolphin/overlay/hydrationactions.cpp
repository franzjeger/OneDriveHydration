// SPDX-License-Identifier: MIT OR Apache-2.0
#include <KAbstractFileItemActionPlugin>
#include "selection.h"
#include <KFileItemListProperties>
#include <KPluginFactory>
#include <QAction>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QIcon>
#include <QMenu>
#include <QPointer>
#include <QStandardPaths>
#include <QTextStream>

namespace
{
constexpr qsizetype kMaxAvailabilityItems = 1000;

QString stripTrailingSlashes(QString path)
{
    while (path.endsWith(QLatin1Char('/')) && path.size() > 1)
        path.chop(1);
    return path;
}
} // namespace

class HydrationActions : public KAbstractFileItemActionPlugin
{
    Q_OBJECT
public:
    explicit HydrationActions(QObject *parent, const QVariantList &) : KAbstractFileItemActionPlugin(parent) {}

    QList<QAction *> actions(const KFileItemListProperties &items, QWidget *parent) override
    {
        if (m_lastMenu) {
            m_lastMenu->deleteLater();
            m_lastMenu = nullptr;
        }
        const auto urls = items.urlList();
        if (urls.isEmpty() || urls.size() > kMaxAvailabilityItems)
            return {};

        QFile config(QStandardPaths::writableLocation(QStandardPaths::GenericConfigLocation)
            + QStringLiteral("/onedrive-hydration/overlay-roots"));
        if (!config.open(QIODevice::ReadOnly | QIODevice::Text)) return {};
        QList<QPair<QString, RootSelection>> rootSelections;
        QStringList seenRoots;
        QTextStream in(&config);
        while (!in.atEnd()) {
            const QString line = stripTrailingSlashes(in.readLine().trimmed());
            if (line.isEmpty() || line.startsWith(QLatin1Char('#')))
                continue;
            const QString canonical = stripTrailingSlashes(QFileInfo(line).canonicalFilePath());
            if (!canonical.isEmpty() && !seenRoots.contains(canonical)) {
                seenRoots << canonical;
                rootSelections.append({canonical, loadRootSelection(canonical)});
            }
        }
        if (rootSelections.isEmpty())
            return {};

        QStringList paths;
        paths.reserve(urls.size());
        for (const auto &url : urls) {
            if (!url.isLocalFile()) return {};
            const QString rawPath = stripTrailingSlashes(url.toLocalFile());
            const QFileInfo rawInfo(rawPath);
            // Reject symlinks and special files before canonicalizing so a
            // symlink cannot smuggle an outside target or act on a link target.
            if (rawInfo.isSymLink() || (!rawInfo.isFile() && !rawInfo.isDir()))
                return {};
            const QString parentCanon = stripTrailingSlashes(QFileInfo(rawInfo.path()).canonicalFilePath());
            if (parentCanon.isEmpty())
                return {};
            const QString path = (parentCanon == QLatin1String("/") ? QString() : parentCanon)
                + QLatin1Char('/') + rawInfo.fileName();
            bool inside = false;
            for (const auto &rootSel : std::as_const(rootSelections)) {
                if (path.startsWith(rootSel.first + QLatin1Char('/'))
                    && rootSel.second.classify(path) == SelectionState::Synced) {
                    inside = true;
                    break;
                }
            }
            if (!inside) return {};
            paths << path;
        }
        if (paths.isEmpty()) return {};
        paths.removeDuplicates();
        if (paths.size() > kMaxAvailabilityItems)
            return {};

        auto *menu = new QMenu(parent);
        m_lastMenu = menu;
        menu->setTitle(tr("OneDrive"));
        menu->setIcon(QIcon::fromTheme(QStringLiteral("onedrive-hydration")));
        const auto add = [&](const QString &label, const QString &icon, const QString &verb) {
            auto *action = menu->addAction(QIcon::fromTheme(icon), label);
            connect(action, &QAction::triggered, this, [this, paths, verb] {
                auto message = QDBusMessage::createMethodCall(
                    QStringLiteral("io.github.franzjeger.OneDriveHydration"),
                    QStringLiteral("/io/github/franzjeger/OneDriveHydration"),
                    QStringLiteral("io.github.franzjeger.OneDriveHydration"),
                    QStringLiteral("StartAvailabilityJob"));
                message << verb << paths;
                // Keep the watcher independent of `this`: KIO may destroy the
                // action plugin as soon as the context menu closes, before the
                // asynchronous D-Bus reply returns.
                auto *call = new QDBusPendingCallWatcher(QDBusConnection::sessionBus().asyncCall(message));
                QPointer<HydrationActions> self(this);
                connect(call, &QDBusPendingCallWatcher::finished, call, [self](QDBusPendingCallWatcher *done) {
                    if (done->reply().type() == QDBusMessage::ErrorMessage && self)
                        Q_EMIT self->error(done->reply().errorMessage());
                    done->deleteLater();
                });
            });
        };
        add(tr("Keep on Device"), QStringLiteral("onedrive-hydration-pinned"), QStringLiteral("keep"));
        add(tr("Free Up Space"), QStringLiteral("cloud-download"), QStringLiteral("free"));
        return {menu->menuAction()};
    }

private:
    QPointer<QMenu> m_lastMenu;
};

K_PLUGIN_CLASS_WITH_JSON(HydrationActions, "hydrationactions.json")
#include "hydrationactions.moc"
