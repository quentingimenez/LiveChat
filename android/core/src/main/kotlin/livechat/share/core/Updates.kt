package livechat.share.core

/** A released version, `X.Y.Z` exactly as the release tooling writes it. */
data class Version(
    val major: Int,
    val minor: Int,
    val patch: Int,
) : Comparable<Version> {
    override fun compareTo(other: Version): Int = compareValuesBy(this, other, { it.major }, { it.minor }, { it.patch })

    override fun toString(): String = "$major.$minor.$patch"

    companion object {
        private val pattern = Regex("(0|[1-9][0-9]{0,4})\\.(0|[1-9][0-9]{0,4})\\.(0|[1-9][0-9]{0,4})")

        fun parse(text: String?): Version? {
            val match = pattern.matchEntire(text?.trim() ?: return null) ?: return null
            val (major, minor, patch) = match.destructured
            return Version(major.toInt(), minor.toInt(), patch.toInt())
        }
    }
}

/** The `version.json` published next to the APK on the `android-latest` release. */
data class UpdateManifest(
    val version: Version,
    val apkUrl: String,
) {
    /** True when [installed] is older than the published version. */
    fun isNewerThan(installed: Version): Boolean = version > installed

    companion object {
        /**
         * Reads the manifest. [trustedPrefix] is the only place an APK may be
         * downloaded from: a manifest that points elsewhere is ignored.
         */
        fun parse(
            text: String,
            trustedPrefix: String,
        ): UpdateManifest? {
            val json = Json.objectOrNull(text)
            val version = Version.parse(Json.string(json, "version")) ?: return null
            val apkUrl = Json.string(json, "apkUrl") ?: return null
            if (!apkUrl.startsWith(trustedPrefix) || apkUrl.any { it.isWhitespace() || it.isISOControl() }) return null
            return UpdateManifest(version, apkUrl)
        }
    }
}
