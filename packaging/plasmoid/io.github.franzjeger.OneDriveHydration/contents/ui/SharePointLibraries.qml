// SPDX-License-Identifier: MIT OR Apache-2.0
pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts
import org.kde.kirigami as Kirigami
import org.kde.plasma.components as PC

ColumnLayout {
    id: sp
    required property var host

    property bool browserOpen: false
    property bool loadingSites: false
    property bool loadingDrives: false
    property bool mutating: false
    property string searchQuery: ""
    property var sites: []
    property var selectedSite: null
    property var drives: []
    property string confirmRemoveDriveId: ""
    property string statusMessage: ""
    property bool statusError: false
    property bool needsReauth: false

    spacing: Kirigami.Units.smallSpacing

    function isSynced(driveId) {
        const libs = sp.host.sharePointLibraries || [];
        for (let i = 0; i < libs.length; i++) {
            if (libs[i].drive_id === driveId) return true;
        }
        return false;
    }

    function loadSites(queryText) {
        if (sp.loadingSites) return;
        sp.loadingSites = true;
        sp.statusMessage = "";
        sp.statusError = false;
        sp.needsReauth = false;
        sp.selectedSite = null;
        sp.drives = [];
        sp.host.listSharePointSites(queryText || "", function(list) {
            sp.loadingSites = false;
            sp.sites = Array.isArray(list) ? list : [];
            if (sp.sites.length === 0) {
                sp.statusMessage = "No matching SharePoint sites found.";
                sp.statusError = false;
            }
        }, function(errMsg) {
            sp.loadingSites = false;
            sp.sites = [];
            sp.statusError = true;
            sp.statusMessage = errMsg || "Could not load SharePoint sites.";
            sp.needsReauth = sp.statusMessage.indexOf("Sites.Read.All") >= 0
                || sp.statusMessage.indexOf("403") >= 0;
        });
    }

    function selectSite(site) {
        sp.selectedSite = site;
        sp.drives = [];
        sp.loadingDrives = true;
        sp.statusMessage = "";
        sp.statusError = false;
        sp.needsReauth = false;
        sp.host.listSharePointDrives(site.id, function(list) {
            sp.loadingDrives = false;
            sp.drives = Array.isArray(list) ? list : [];
            if (sp.drives.length === 0) {
                sp.statusMessage = "No document libraries found on this site.";
            }
        }, function(errMsg) {
            sp.loadingDrives = false;
            sp.drives = [];
            sp.statusError = true;
            sp.statusMessage = errMsg || "Could not load document libraries.";
            sp.needsReauth = sp.statusMessage.indexOf("Sites.Read.All") >= 0
                || sp.statusMessage.indexOf("403") >= 0;
        });
    }

    function addDrive(site, drive) {
        if (sp.mutating) return;
        sp.mutating = true;
        sp.statusMessage = "";
        sp.statusError = false;
        sp.host.addSharePointLibrary(
            site.id,
            site.display_name || site.name || "",
            drive.id,
            drive.name || "Documents",
            "",
            function(added) {
                sp.mutating = false;
                sp.statusError = false;
                const folder = (added && added.folder_name) ? added.folder_name : drive.name;
                sp.statusMessage = "Syncing SharePoint/" + folder + ".";
            },
            function(errMsg) {
                sp.mutating = false;
                sp.statusError = true;
                sp.statusMessage = errMsg || "Could not add SharePoint library.";
            }
        );
    }

    function confirmRemove(driveId) {
        if (sp.mutating) return;
        sp.mutating = true;
        sp.confirmRemoveDriveId = "";
        sp.statusMessage = "";
        sp.statusError = false;
        sp.host.removeSharePointLibrary(driveId, function(summary) {
            sp.mutating = false;
            sp.statusError = false;
            const folder = (summary && summary.folder_name) ? summary.folder_name : "library";
            sp.statusMessage = "Disconnected SharePoint/" + folder + " (cloud files untouched).";
        }, function(errMsg) {
            sp.mutating = false;
            sp.statusError = true;
            sp.statusMessage = errMsg || "Could not disconnect SharePoint library.";
        });
    }

    PC.Label {
        text: "SharePoint libraries"
        font.bold: true
    }
    PC.Label {
        Layout.fillWidth: true
        text: "Synced libraries appear inside SharePoint/ in your OneDrive folder with full two-way sync."
        textFormat: Text.PlainText
        wrapMode: Text.Wrap
        font: Kirigami.Theme.smallFont
        opacity: 0.75
    }

    PC.Label {
        visible: (sp.host.sharePointLibraries || []).length === 0
        text: "No SharePoint libraries synced yet."
        textFormat: Text.PlainText
        opacity: 0.7
    }

    Repeater {
        model: sp.host.sharePointLibraries || []
        delegate: ColumnLayout {
            id: libRow
            required property var modelData
            Layout.fillWidth: true
            spacing: Kirigami.Units.smallSpacing / 2

            RowLayout {
                Layout.fillWidth: true
                spacing: Kirigami.Units.smallSpacing
                Kirigami.Icon {
                    source: "folder-cloud"
                    Layout.preferredWidth: Kirigami.Units.iconSizes.small
                    Layout.preferredHeight: Kirigami.Units.iconSizes.small
                }
                ColumnLayout {
                    Layout.fillWidth: true
                    spacing: 0
                    PC.Label {
                        Layout.fillWidth: true
                        text: libRow.modelData.folder_name || ""
                        textFormat: Text.PlainText
                        elide: Text.ElideMiddle
                        font.bold: true
                    }
                    PC.Label {
                        Layout.fillWidth: true
                        text: (libRow.modelData.site_name || "") + " · " + (libRow.modelData.drive_name || "")
                        textFormat: Text.PlainText
                        elide: Text.ElideMiddle
                        font: Kirigami.Theme.smallFont
                        opacity: 0.7
                    }
                }
                PC.ToolButton {
                    icon.name: "document-open-folder"
                    Accessible.name: "Open SharePoint/" + (libRow.modelData.folder_name || "")
                    onClicked: sp.host.openRelativeFolder("SharePoint/" + (libRow.modelData.folder_name || ""))
                }
                PC.ToolButton {
                    objectName: "removeSharePoint_" + (libRow.modelData.drive_id || "")
                    icon.name: "list-remove"
                    enabled: !sp.mutating
                    Accessible.name: "Disconnect " + (libRow.modelData.folder_name || "")
                    onClicked: sp.confirmRemoveDriveId = libRow.modelData.drive_id
                }
            }

            RowLayout {
                visible: sp.confirmRemoveDriveId === libRow.modelData.drive_id
                Layout.fillWidth: true
                spacing: Kirigami.Units.smallSpacing
                PC.Label {
                    Layout.fillWidth: true
                    text: "Stop syncing? Online-only placeholders are removed locally; nothing in SharePoint is deleted."
                    textFormat: Text.PlainText
                    wrapMode: Text.Wrap
                    font: Kirigami.Theme.smallFont
                }
                PC.Button {
                    objectName: "confirmRemoveSharePoint"
                    text: "Stop syncing"
                    enabled: !sp.mutating
                    onClicked: sp.confirmRemove(libRow.modelData.drive_id)
                }
                PC.Button {
                    text: "Cancel"
                    onClicked: sp.confirmRemoveDriveId = ""
                }
            }
        }
    }

    RowLayout {
        Layout.fillWidth: true
        PC.Button {
            objectName: "browseSharePointButton"
            text: sp.browserOpen ? "Hide site browser" : "Add SharePoint library…"
            icon.name: sp.browserOpen ? "arrow-up" : "list-add"
            enabled: !sp.mutating
            onClicked: {
                sp.browserOpen = !sp.browserOpen;
                if (sp.browserOpen && sp.sites.length === 0 && !sp.loadingSites) {
                    sp.loadSites(sp.searchQuery);
                }
            }
        }
    }

    ColumnLayout {
        visible: sp.browserOpen
        Layout.fillWidth: true
        spacing: Kirigami.Units.smallSpacing

        RowLayout {
            Layout.fillWidth: true
            spacing: Kirigami.Units.smallSpacing
            PC.TextField {
                id: queryField
                objectName: "sharePointSearchField"
                Layout.fillWidth: true
                placeholderText: "Search SharePoint sites…"
                text: sp.searchQuery
                onTextChanged: sp.searchQuery = text
                onAccepted: sp.loadSites(sp.searchQuery)
            }
            PC.Button {
                objectName: "sharePointSearchButton"
                text: sp.loadingSites ? "Searching…" : "Search"
                enabled: !sp.loadingSites
                onClicked: sp.loadSites(sp.searchQuery)
            }
        }

        Repeater {
            model: sp.sites
            delegate: ColumnLayout {
                id: siteRow
                required property var modelData
                Layout.fillWidth: true
                spacing: Kirigami.Units.smallSpacing / 2

                RowLayout {
                    Layout.fillWidth: true
                    PC.Label {
                        Layout.fillWidth: true
                        text: siteRow.modelData.display_name || siteRow.modelData.name || ""
                        textFormat: Text.PlainText
                        elide: Text.ElideMiddle
                        font.bold: sp.selectedSite && sp.selectedSite.id === siteRow.modelData.id
                    }
                    PC.Button {
                        objectName: "selectSite_" + (siteRow.modelData.id || "")
                        text: (sp.selectedSite && sp.selectedSite.id === siteRow.modelData.id) ? "Selected" : "Libraries"
                        enabled: !sp.loadingDrives
                        onClicked: sp.selectSite(siteRow.modelData)
                    }
                }

                ColumnLayout {
                    visible: sp.selectedSite !== null && sp.selectedSite.id === siteRow.modelData.id
                    Layout.fillWidth: true
                    Layout.leftMargin: Kirigami.Units.largeSpacing
                    spacing: Kirigami.Units.smallSpacing / 2

                    PC.Label {
                        visible: sp.loadingDrives
                        text: "Loading document libraries…"
                        font: Kirigami.Theme.smallFont
                        opacity: 0.7
                    }

                    Repeater {
                        model: (sp.selectedSite && sp.selectedSite.id === siteRow.modelData.id) ? sp.drives : []
                        delegate: RowLayout {
                            id: driveRow
                            required property var modelData
                            Layout.fillWidth: true
                            PC.Label {
                                Layout.fillWidth: true
                                text: driveRow.modelData.name || "Documents"
                                textFormat: Text.PlainText
                                elide: Text.ElideMiddle
                            }
                            PC.Button {
                                objectName: "syncDrive_" + (driveRow.modelData.id || "")
                                readonly property bool alreadySynced: sp.isSynced(driveRow.modelData.id)
                                text: alreadySynced ? "Synced" : (sp.mutating ? "Adding…" : "Sync")
                                enabled: !alreadySynced && !sp.mutating
                                onClicked: sp.addDrive(siteRow.modelData, driveRow.modelData)
                            }
                        }
                    }
                }
            }
        }
    }

    ColumnLayout {
        visible: sp.statusMessage !== ""
        Layout.fillWidth: true
        spacing: Kirigami.Units.smallSpacing / 2
        PC.Label {
            Layout.fillWidth: true
            text: sp.statusMessage
            textFormat: Text.PlainText
            wrapMode: Text.Wrap
            color: sp.statusError ? Kirigami.Theme.negativeTextColor : Kirigami.Theme.positiveTextColor
        }
        PC.Button {
            objectName: "sharePointReauthButton"
            visible: sp.needsReauth
            text: sp.host.enrollmentBusy ? "Waiting for browser…" : "Sign in to enable SharePoint"
            icon.name: "system-log-in"
            enabled: !sp.host.enrollmentBusy
            onClicked: sp.host.beginEnrollment()
        }
    }
}
