package org.mobileterm.debian

import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileNotFoundException

/**
 * Shows the folder mounted at `/mnt/shared` in the system Files app.
 *
 * A document id is the path below that folder. Ids that lead outside it, also
 * through a symlink made inside Alpine, are rejected.
 */
class SharedFolderProvider : DocumentsProvider() {
    private val base: File get() = folder(context!!)

    override fun onCreate() = true

    override fun queryRoots(projection: Array<out String>?): Cursor =
        MatrixCursor(projection ?: ROOT_COLUMNS).apply {
            newRow()
                .add(Root.COLUMN_ROOT_ID, ROOT)
                .add(Root.COLUMN_DOCUMENT_ID, ROOT)
                .add(Root.COLUMN_TITLE, "MobileTerm")
                .add(Root.COLUMN_SUMMARY, "/mnt/shared")
                .add(Root.COLUMN_ICON, R.mipmap.ic_launcher)
                .add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_CREATE or Root.FLAG_SUPPORTS_IS_CHILD)
                .add(Root.COLUMN_AVAILABLE_BYTES, base.usableSpace)
        }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor =
        MatrixCursor(projection ?: DOCUMENT_COLUMNS).also { addRow(it, file(documentId)) }

    override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?, sortOrder: String?): Cursor {
        val cursor = MatrixCursor(projection ?: DOCUMENT_COLUMNS)
        file(parentDocumentId).listFiles()?.filter(::isInside)?.forEach { addRow(cursor, it) }
        cursor.setNotificationUri(context!!.contentResolver, childrenUri(parentDocumentId))
        return cursor
    }

    override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor =
        ParcelFileDescriptor.open(file(documentId), ParcelFileDescriptor.parseMode(mode))

    override fun createDocument(parentDocumentId: String, mimeType: String, displayName: String): String {
        val parent = file(parentDocumentId)
        val name = safeName(displayName)
        var target = File(parent, name)
        var number = 1
        while (target.exists()) {
            val dot = name.lastIndexOf('.').takeIf { it > 0 } ?: name.length
            target = File(parent, "${name.substring(0, dot)} (${number++})${name.substring(dot)}")
        }
        val created = if (mimeType == Document.MIME_TYPE_DIR) target.mkdir() else target.createNewFile()
        if (!created) throw FileNotFoundException("Could not create $displayName")
        changed(parentDocumentId)
        return id(target)
    }

    override fun deleteDocument(documentId: String) {
        val target = file(documentId)
        if (documentId == ROOT || !target.deleteRecursively()) throw FileNotFoundException("Could not delete $documentId")
        changed(id(target.parentFile!!))
    }

    override fun renameDocument(documentId: String, displayName: String): String {
        val source = file(documentId)
        val target = File(source.parentFile, safeName(displayName))
        if (documentId == ROOT || target.exists() || !source.renameTo(target)) {
            throw FileNotFoundException("Could not rename $documentId")
        }
        changed(id(source.parentFile!!))
        return id(target)
    }

    override fun isChildDocument(parentDocumentId: String, documentId: String): Boolean =
        file(documentId).canonicalPath.startsWith(file(parentDocumentId).canonicalPath + File.separator)

    private fun file(documentId: String): File {
        val file = if (documentId == ROOT) base else File(base, documentId.removePrefix("$ROOT/"))
        if (!file.exists() || !isInside(file)) throw FileNotFoundException(documentId)
        return file
    }

    private fun isInside(file: File): Boolean {
        val root = base.canonicalPath
        val path = file.canonicalPath
        return path == root || path.startsWith(root + File.separator)
    }

    private fun id(file: File): String = if (file == base) ROOT else "$ROOT/${file.relativeTo(base).path}"

    private fun safeName(name: String): String {
        if (name.isEmpty() || name == "." || name == ".." || '/' in name) throw FileNotFoundException("Bad name: $name")
        return name
    }

    private fun childrenUri(documentId: String) = DocumentsContract.buildChildDocumentsUri(AUTHORITY, documentId)

    private fun changed(parentDocumentId: String) {
        context!!.contentResolver.notifyChange(childrenUri(parentDocumentId), null)
    }

    private fun addRow(cursor: MatrixCursor, file: File) {
        val directory = file.isDirectory
        var flags = if (directory) Document.FLAG_DIR_SUPPORTS_CREATE else Document.FLAG_SUPPORTS_WRITE
        if (file != base) flags = flags or Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME
        val type = if (directory) {
            Document.MIME_TYPE_DIR
        } else {
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase()) ?: "application/octet-stream"
        }
        cursor.newRow()
            .add(Document.COLUMN_DOCUMENT_ID, id(file))
            .add(Document.COLUMN_DISPLAY_NAME, if (file == base) "MobileTerm" else file.name)
            .add(Document.COLUMN_MIME_TYPE, type)
            .add(Document.COLUMN_SIZE, file.length())
            .add(Document.COLUMN_LAST_MODIFIED, file.lastModified())
            .add(Document.COLUMN_FLAGS, flags)
    }

    companion object {
        private const val AUTHORITY = "org.mobileterm.debian.shared"
        private const val ROOT = "shared"
        private val ROOT_COLUMNS = arrayOf(
            Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_SUMMARY,
            Root.COLUMN_ICON, Root.COLUMN_FLAGS, Root.COLUMN_AVAILABLE_BYTES,
        )
        private val DOCUMENT_COLUMNS = arrayOf(
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS,
        )

        fun folder(context: Context): File = File(context.filesDir, "shared").apply { mkdirs() }
    }
}
