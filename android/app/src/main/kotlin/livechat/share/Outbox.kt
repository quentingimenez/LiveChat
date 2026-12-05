package livechat.share

import android.annotation.SuppressLint
import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import livechat.share.core.FileNames
import java.io.File
import java.io.IOException
import java.util.UUID

/** The phone has no room for a copy of the shared file. */
class NoSpaceException : IOException("not enough free space")

/**
 * Private copies of the shared files, kept until they are sent.
 *
 * The right to read a shared file ends with the activity that received it,
 * long before a big upload does: the file is copied first.
 */
class Outbox(
    context: Context,
) {
    private val resolver = context.applicationContext.contentResolver
    val root: File = File(context.applicationContext.cacheDir, "outbox")

    class Entry(
        val file: File,
        val filename: String,
        val mimeType: String?,
    )

    @Throws(IOException::class)
    fun copy(
        uri: Uri,
        declaredType: String?,
    ): Entry {
        try {
            val mimeType = resolver.getType(uri) ?: declaredType?.takeUnless { '*' in it }
            val (displayName, size) = describe(uri)
            if (size != null && size > freeBytes()) throw NoSpaceException()
            val folder = File(root, UUID.randomUUID().toString())
            if (!folder.mkdirs()) throw IOException("cannot create the outbox folder")
            val file = File(folder, "media")
            try {
                val input = resolver.openInputStream(uri) ?: throw IOException("the shared file cannot be opened")
                input.use { source -> file.outputStream().use { source.copyTo(it, BUFFER_SIZE) } }
            } catch (error: IOException) {
                folder.deleteRecursively()
                throw if (freeBytes() < BUFFER_SIZE) NoSpaceException() else error
            }
            return Entry(file, FileNames.sanitize(displayName, mimeType), mimeType)
        } catch (error: SecurityException) {
            throw IOException("the shared file may not be read", error)
        }
    }

    /**
     * Room left for a copy. A cautious figure on purpose: it ignores the cache
     * Android could clear, and a copy that still runs out of room fails cleanly.
     */
    @SuppressLint("UsableSpace")
    private fun freeBytes(): Long {
        root.mkdirs()
        return root.usableSpace
    }

    /** True for a file this outbox made: nothing else is ever uploaded or deleted. */
    fun owns(file: File): Boolean {
        val folder = file.canonicalFile.parentFile ?: return false
        return folder.parentFile == root.canonicalFile
    }

    fun discard(file: File) {
        if (owns(file)) file.canonicalFile.parentFile?.deleteRecursively()
    }

    /** Removes copies nothing will send anymore (a dismissed failure, a killed process). */
    fun sweep(
        now: Long = System.currentTimeMillis(),
        maxAgeMs: Long = MAX_AGE_MS,
    ) {
        root.listFiles()?.forEach { if (now - it.lastModified() > maxAgeMs) it.deleteRecursively() }
    }

    private fun describe(uri: Uri): Pair<String?, Long?> {
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) {
                val name = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                val size = cursor.getColumnIndex(OpenableColumns.SIZE)
                return Pair(
                    if (name >= 0 && !cursor.isNull(name)) cursor.getString(name) else null,
                    if (size >= 0 && !cursor.isNull(size)) cursor.getLong(size) else null,
                )
            }
        }
        return Pair(uri.lastPathSegment, null)
    }

    companion object {
        const val MAX_AGE_MS = 24L * 60 * 60 * 1000
        private const val BUFFER_SIZE = 256 * 1024
    }
}
