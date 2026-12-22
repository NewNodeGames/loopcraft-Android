package ai.storyteller.loopcraft

import android.content.Context
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.util.Log
import android.widget.Toast
import androidx.documentfile.provider.DocumentFile
import java.io.File
import java.io.IOException
import java.util.UUID

/**
 * Copies Android Storage Access Framework (SAF) `content://` documents into app-private staging
 * files for LoopCraft's Rust engine, and streams saved/exported staging files back out to SAF URIs.
 */
object SafBridge {
    private const val TAG = "LoopCraftSAF"
    private const val MAX_IMPORT_BYTES = 512L * 1024L * 1024L // 512 MiB cap against hostile inputs
    private const val MAX_IMPORT_FILES = 4000 // folder-import cap, keeps the picker return bounded

    /** Shows `message` on the UI thread; safe to call from the SAF I/O executor. */
    private fun toast(context: Context, message: String) {
        Handler(Looper.getMainLooper()).post {
            Toast.makeText(context.applicationContext, message, Toast.LENGTH_LONG).show()
        }
    }

    fun sanitizeName(raw: String?, fallback: String): String {
        val candidate = (raw ?: "").substringAfterLast('/').substringAfterLast('\\').trim()
        val cleaned = candidate.replace(Regex("[^A-Za-z0-9._ -]"), "_").trim('.')
        return if (cleaned.isEmpty()) fallback else cleaned.take(120)
    }

    fun queryDisplayName(context: Context, uri: Uri, fallback: String): String {
        return try {
            context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (idx >= 0) sanitizeName(cursor.getString(idx), fallback) else fallback
                } else {
                    fallback
                }
            } ?: fallback
        } catch (err: Exception) {
            Log.w(TAG, "queryDisplayName failed: ${err.message}")
            fallback
        }
    }

    /** Copies an opened `content://` document into `<filesDir>/imported/<uuid>_<name>`. */
    fun importDocument(context: Context, uri: Uri, fallbackName: String): File? {
        val name = queryDisplayName(context, uri, fallbackName)
        val dir = File(context.filesDir, "imported").apply { mkdirs() }
        val shortId = UUID.randomUUID().toString().take(8)
        val target = File(dir, "${shortId}_$name")
        return try {
            context.contentResolver.openInputStream(uri)?.use { input ->
                target.outputStream().use { output ->
                    val buffer = ByteArray(64 * 1024)
                    var total = 0L
                    while (true) {
                        val read = input.read(buffer)
                        if (read <= 0) break
                        total += read
                        if (total > MAX_IMPORT_BYTES) {
                            throw IOException("File exceeds 512 MiB import limit")
                        }
                        output.write(buffer, 0, read)
                    }
                    output.flush()
                }
            } ?: run {
                Log.w(TAG, "openInputStream returned null for $uri")
                return null
            }
            target
        } catch (err: Exception) {
            Log.w(TAG, "importDocument failed for $uri: ${err.message}")
            target.delete()
            null
        }
    }

    /**
     * A document created by `ACTION_CREATE_DOCUMENT` is named what the user typed in the save
     * sheet. When that cleared the suggested file's extension ("mysong" for "untitled.loopproj"),
     * rename the document to carry it, so the destination file matches the name the engine
     * writes locally. Best-effort: a provider that refuses to rename keeps its original URI.
     */
    fun ensureExtension(context: Context, uri: Uri, suggestedName: String): Uri {
        val ext = suggestedName.substringAfterLast('.', "")
        if (ext.isEmpty()) return uri
        val name = queryDisplayName(context, uri, suggestedName)
        if (name.isEmpty() || name.contains('.')) return uri
        return try {
            DocumentsContract.renameDocument(context.contentResolver, uri, "$name.$ext") ?: uri
        } catch (err: Exception) {
            Log.w(TAG, "renameDocument failed: ${err.message}")
            uri
        }
    }

    /**
     * Copies a picked SAF folder tree into a local staging directory, so the browser's
     * Files tab can list and audition its contents through the plain filesystem.
     * Returns false (with a toast) when the caps stopped the import short.
     */
    fun importTree(context: Context, treeUri: Uri, destDir: File): Boolean {
        val root = DocumentFile.fromTreeUri(context, treeUri) ?: run {
            Log.w(TAG, "importTree: cannot open $treeUri")
            toast(context, "Couldn't open the chosen folder")
            return false
        }
        var total = 0L
        var files = 0
        var truncated = false
        fun walk(src: DocumentFile, dst: File) {
            if (truncated) return
            for (child in src.listFiles()) {
                if (truncated) return
                if (child.isDirectory) {
                    val sub = File(dst, sanitizeName(child.name, "folder"))
                    sub.mkdirs()
                    walk(child, sub)
                } else if (child.isFile) {
                    if (files >= MAX_IMPORT_FILES || total + child.length() > MAX_IMPORT_BYTES) {
                        truncated = true
                        return
                    }
                    val target = File(dst, sanitizeName(child.name, "file.bin"))
                    try {
                        val input = context.contentResolver.openInputStream(child.uri) ?: run {
                            truncated = true
                            return
                        }
                        input.use { ins ->
                            target.outputStream().use { out ->
                                val buffer = ByteArray(64 * 1024)
                                while (true) {
                                    val read = ins.read(buffer)
                                    if (read <= 0) break
                                    total += read
                                    if (total > MAX_IMPORT_BYTES) {
                                        truncated = true
                                        break
                                    }
                                    out.write(buffer, 0, read)
                                }
                                out.flush()
                            }
                        }
                        if (!truncated) files++
                    } catch (err: Exception) {
                        Log.w(TAG, "importTree: ${child.name} failed: ${err.message}")
                        truncated = true
                        return
                    }
                }
            }
        }
        walk(root, destDir)
        if (truncated) {
            Log.w(TAG, "importTree stopped at $files files / $total bytes")
            toast(context, "Folder only partly imported ($MAX_IMPORT_FILES files or 512 MB max)")
        }
        return !truncated
    }

    /** Allocates a local staging path corresponding to a newly created SAF document URI. */
    fun allocateStagingFile(context: Context, uri: Uri, fallbackName: String): File {
        val name = queryDisplayName(context, uri, fallbackName)
        val dir = File(context.filesDir, "exports").apply { mkdirs() }
        val shortId = UUID.randomUUID().toString().take(8)
        return File(dir, "${shortId}_$name")
    }

    /** Allocates a local staging folder for multi-file SAF tree exports (e.g. stems). */
    fun allocateStagingDir(context: Context): File {
        val root = File(context.cacheDir, "saf_trees").apply { mkdirs() }
        return File(root, UUID.randomUUID().toString().take(12)).apply { mkdirs() }
    }

    /** Writes a local staging file or directory back to a SAF document URI or folder tree. */
    fun writeBack(context: Context, localPath: String, safUriString: String, isTree: Boolean) {
        val localFile = File(localPath)
        if (!localFile.exists()) {
            Log.w(TAG, "writeBack skipped; missing local path: $localPath")
            return
        }
        val uri = Uri.parse(safUriString)
        try {
            if (isTree) {
                val tree = DocumentFile.fromTreeUri(context, uri)
                    ?: throw IOException("Unable to open SAF folder tree $safUriString")
                if (localFile.isDirectory) {
                    copyDirectoryToTree(context, localFile, tree)
                } else {
                    copyFileToTree(context, localFile, tree)
                }
            } else if (localFile.isFile) {
                streamFileToUri(context, localFile, uri)
            } else {
                Log.w(TAG, "writeBack skipped; cannot write directory to single document URI: $localPath")
            }
        } catch (err: Exception) {
            Log.e(TAG, "writeBack failed for $localPath -> $safUriString: ${err.message}")
            toast(context, "Couldn't write to the chosen location: ${err.message}")
        }
    }

    private fun copyFileToTree(context: Context, localFile: File, tree: DocumentFile) {
        val fileName = sanitizeName(localFile.name, "export.bin")
        val mime = guessMime(fileName)
        val existing = tree.findFile(fileName)
        val dest = existing ?: tree.createFile(mime, fileName)
            ?: throw IOException("Unable to create $fileName in SAF folder")
        streamFileToUri(context, localFile, dest.uri)
    }

    private fun copyDirectoryToTree(context: Context, dir: File, tree: DocumentFile) {
        val children = dir.listFiles() ?: return
        for (child in children) {
            if (child.isDirectory) {
                val name = sanitizeName(child.name, "folder")
                val sub = tree.findFile(name)?.takeIf { it.isDirectory }
                    ?: tree.createDirectory(name)
                    ?: throw IOException("Unable to create folder $name in SAF folder")
                copyDirectoryToTree(context, child, sub)
            } else if (child.isFile) {
                copyFileToTree(context, child, tree)
            }
        }
    }

    private fun streamFileToUri(context: Context, source: File, dest: Uri) {
        // "wt" truncates where the provider supports it; a few documents providers reject the
        // mode outright, so fall back to "w" (which truncates just the same) before giving up.
        val output = try {
            context.contentResolver.openOutputStream(dest, "wt")
        } catch (err: Exception) {
            Log.w(TAG, "openOutputStream(wt) failed: ${err.message}")
            null
        } ?: context.contentResolver.openOutputStream(dest, "w")
            ?: throw IOException("openOutputStream returned null for $dest")
        output.use { out ->
            source.inputStream().use { input ->
                input.copyTo(out, bufferSize = 64 * 1024)
            }
            out.flush()
        }
    }

    private fun guessMime(fileName: String): String {
        return when (fileName.substringAfterLast('.', "").lowercase()) {
            "wav" -> "audio/wav"
            "flac" -> "audio/flac"
            "mp3" -> "audio/mpeg"
            "ogg" -> "audio/ogg"
            "mid", "midi" -> "audio/midi"
            "zip" -> "application/zip"
            else -> "application/octet-stream"
        }
    }
}
