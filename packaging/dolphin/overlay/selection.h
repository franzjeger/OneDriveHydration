// SPDX-License-Identifier: MIT OR Apache-2.0
#pragma once
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QString>
#include <QStringList>
#include <cerrno>
#include <sys/xattr.h>

enum class SelectionState { Synced, Excluded, Unknown };

struct RootSelection {
    bool valid = true;
    QStringList excludedPrefixes;

    bool operator==(const RootSelection &other) const
    {
        return valid == other.valid && excludedPrefixes == other.excludedPrefixes;
    }

    bool operator!=(const RootSelection &other) const
    {
        return !(*this == other);
    }

    SelectionState classify(const QString &path) const
    {
        if (!valid) return SelectionState::Unknown;
        for (const auto &prefix : excludedPrefixes) {
            if (path == prefix || path.startsWith(prefix + QLatin1Char('/')))
                return SelectionState::Excluded;
        }
        return SelectionState::Synced;
    }
};

inline RootSelection loadRootSelection(const QString &root, QByteArray *rawOut = nullptr)
{
    RootSelection out;
    QString cleanRoot = root;
    while (cleanRoot.endsWith(QLatin1Char('/')) && cleanRoot.size() > 1)
        cleanRoot.chop(1);
    const QByteArray name = QFile::encodeName(cleanRoot);
    char bytes[16001];
    const auto count = lgetxattr(name.constData(), "user.hydration.selection", bytes, sizeof(bytes));
    if (count < 0) {
        out.valid = (errno == ENODATA);
        if (rawOut) rawOut->clear();
        return out;
    }
    if (count > 16000) {
        out.valid = false;
        if (rawOut) rawOut->clear();
        return out;
    }
    const QByteArray payload(bytes, count);
    if (rawOut) *rawOut = payload;
    const auto document = QJsonDocument::fromJson(payload);
    if (!document.isArray()) {
        out.valid = false;
        return out;
    }
    const auto array = document.array();
    out.excludedPrefixes.reserve(array.size());
    for (const auto &value : array) {
        if (!value.isString()) {
            out.valid = false;
            out.excludedPrefixes.clear();
            return out;
        }
        const QString entry = value.toString();
        if (entry.isEmpty() || entry.startsWith(QLatin1Char('/')) || entry.endsWith(QLatin1Char('/'))) {
            out.valid = false;
            out.excludedPrefixes.clear();
            return out;
        }
        const QStringList segments = entry.split(QLatin1Char('/'));
        for (const auto &seg : segments) {
            if (seg.isEmpty() || seg == QLatin1String(".") || seg == QLatin1String("..")) {
                out.valid = false;
                out.excludedPrefixes.clear();
                return out;
            }
        }
        out.excludedPrefixes.append(cleanRoot + QLatin1Char('/') + entry);
    }
    return out;
}

inline SelectionState selectionState(const QString &root, const QString &path)
{
    return loadRootSelection(root).classify(path);
}
