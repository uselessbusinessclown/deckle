package org.deckle.android

import org.json.JSONObject

data class ArchiveIndexFileUi(
    val path: String,
    val bytes: Long,
    val sha256: String,
    val sheetRange: Pair<Int, Int>?
)

data class ArchiveIndexUi(
    val title: String,
    val jobId: String,
    val docUuid: String,
    val formatVersion: String,
    val ink: String,
    val archivalClass: String,
    val compression: String,
    val encryption: String,
    val dataSheets: Int,
    val sheetLossTolerance: Int,
    val redacted: Boolean,
    val fileCount: Int,
    val totalInputBytes: Long,
    val files: List<ArchiveIndexFileUi>
) {
    companion object {
        fun fromJson(raw: String): ArchiveIndexUi {
            val obj = JSONObject(raw)
            val filesArr = obj.optJSONArray("files")
            val files = buildList {
                if (filesArr != null) {
                    for (i in 0 until filesArr.length()) {
                        val f = filesArr.getJSONObject(i)
                        val sr = f.optJSONArray("sheet_range")
                        val range = if (sr != null && sr.length() == 2) {
                            Pair(sr.getInt(0), sr.getInt(1))
                        } else {
                            null
                        }
                        add(
                            ArchiveIndexFileUi(
                                path = f.getString("path"),
                                bytes = f.getLong("bytes"),
                                sha256 = f.getString("sha256"),
                                sheetRange = range
                            )
                        )
                    }
                }
            }
            return ArchiveIndexUi(
                title = obj.optString("title", "Untitled Archive"),
                jobId = obj.optString("job_id", ""),
                docUuid = obj.optString("doc_uuid", ""),
                formatVersion = obj.optString("format_version", "0x0200"),
                ink = obj.optString("ink", "k"),
                archivalClass = obj.optString("archival_class", "long-term-archival"),
                compression = obj.optString("compression", "auto"),
                encryption = obj.optString("encryption", "none"),
                dataSheets = obj.optInt("data_sheets", 0),
                sheetLossTolerance = obj.optInt("sheet_loss_tolerance", 0),
                redacted = obj.optBoolean("redacted", false),
                fileCount = obj.optInt("file_count", files.size),
                totalInputBytes = obj.optLong("total_input_bytes", 0L),
                files = files
            )
        }
    }
}

fun formatBytes(bytes: Long): String {
    return when {
        bytes < 1024L -> "$bytes B"
        bytes < 1024L * 1024L -> String.format("%.1f KiB", bytes / 1024.0)
        else -> String.format("%.2f MiB", bytes / (1024.0 * 1024.0))
    }
}
