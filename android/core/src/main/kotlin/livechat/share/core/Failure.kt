package livechat.share.core

import kotlinx.serialization.json.JsonObject

/**
 * Why a send or a pairing did not work, with the sentence shown to the user.
 *
 * The sentences are written here from the stable machine codes of the server.
 * The server's own `message` is never shown: it can carry tool output.
 */
data class Failure(
    val kind: Kind,
    val message: String,
    val status: Int? = null,
    val mediaCode: String? = null,
) {
    enum class Kind {
        INVALID_REQUEST,
        NOT_PAIRED_ANYMORE,
        FORBIDDEN,
        MEDIA,
        DISABLED,
        UNAVAILABLE,
        BUSY,
        TOO_LARGE,
        SERVER,
        NETWORK,
        PAIRING,
        TRACKING_LOST,
        UNEXPECTED,
    }

    /** The phone has to be paired again before anything can be sent. */
    val needsPairing: Boolean get() = kind == Kind.NOT_PAIRED_ANYMORE || kind == Kind.DISABLED

    /** Sending the same thing again later can work. */
    val retryable: Boolean
        get() = kind == Kind.UNAVAILABLE || kind == Kind.BUSY || kind == Kind.SERVER || kind == Kind.NETWORK
}

object Failures {
    private val mediaMessages =
        mapOf(
            "UNSUPPORTED_SOURCE" to "Ce lien ou ce format n’est pas pris en charge.",
            "PRIVATE_OR_AUTH_REQUIRED" to "Ce média est privé ou demande une connexion.",
            "DRM_PROTECTED" to "Ce média est protégé (DRM) et ne peut pas être récupéré.",
            "MEDIA_NOT_FOUND" to "Média introuvable à cette adresse.",
            "BOARD_STORAGE_LIMIT_REACHED" to "La board de la guilde est pleine.",
            "CACHE_STORAGE_LIMIT_REACHED" to "Le stockage du serveur est plein.",
            "VIDEO_TOO_LONG" to "Cette vidéo est trop longue pour ce serveur.",
            "FILE_TOO_LARGE" to "Fichier trop volumineux pour le serveur.",
            "INVALID_MEDIA" to "Ce fichier n’est pas un média lisible.",
            "TRANSCODE_FAILED" to "Le serveur n’a pas pu convertir ce média.",
            "DOWNLOAD_TIMEOUT" to "Le téléchargement a pris trop de temps.",
            "DOWNLOAD_FAILED" to "Le téléchargement du média a échoué.",
            "LIVE_OFFLINE" to "Ce direct n’est pas en ligne pour le moment.",
        )

    const val DEFAULT_MEDIA_MESSAGE = "Le serveur n’a pas pu récupérer ce média."
    const val NETWORK_MESSAGE = "Impossible de joindre le serveur LiveChat. Vérifiez la connexion."
    const val UNEXPECTED_REPLY_MESSAGE = "Réponse inattendue du serveur LiveChat."
    const val TRACKING_LOST_MESSAGE = "Le serveur a perdu le suivi de cet envoi (redémarrage ?)."

    fun network(): Failure = Failure(Failure.Kind.NETWORK, NETWORK_MESSAGE)

    fun unexpectedReply(status: Int): Failure = Failure(Failure.Kind.UNEXPECTED, UNEXPECTED_REPLY_MESSAGE, status)

    fun trackingLost(): Failure = Failure(Failure.Kind.TRACKING_LOST, TRACKING_LOST_MESSAGE, 404)

    /** An error answer of `POST /ingest`, `POST /ingest/file` or `GET /ingest/ingestions/{id}`. */
    fun http(
        status: Int,
        body: String,
    ): Failure {
        val json = Json.objectOrNull(body)
        val error = Json.string(json, "error") ?: ""
        return when {
            status == 400 || error == "invalid_payload" -> {
                Failure(Failure.Kind.INVALID_REQUEST, "Le serveur LiveChat a refusé cet envoi (requête invalide).", status)
            }

            error == "ingest_token_expired" -> {
                Failure(
                    Failure.Kind.NOT_PAIRED_ANYMORE,
                    "L’appairage a expiré. Appairez de nouveau ce téléphone depuis la board LiveChat.",
                    status,
                )
            }

            status == 401 || error == "unauthorized" -> {
                Failure(
                    Failure.Kind.NOT_PAIRED_ANYMORE,
                    "Ce téléphone n’est plus autorisé. Appairez-le de nouveau depuis la board LiveChat.",
                    status,
                )
            }

            status == 413 || error == "payload_too_large" -> {
                Failure(Failure.Kind.TOO_LARGE, "Fichier trop volumineux pour le serveur.", status)
            }

            status == 422 || error == "media_ingestion_failed" -> {
                media(Json.string(json, "code"), status)
            }

            error == "forbidden_role" -> {
                Failure(Failure.Kind.FORBIDDEN, "Votre rôle ne permet pas d’envoyer des médias sur ce serveur.", status)
            }

            status == 403 -> {
                Failure(Failure.Kind.FORBIDDEN, "Le serveur LiveChat a refusé cette action pour ce téléphone.", status)
            }

            // The server also answers this when the last paired device was revoked.
            error == "ingest_api_disabled" -> {
                Failure(
                    Failure.Kind.DISABLED,
                    "Ce serveur n’accepte plus les envois de ce téléphone. Appairez-le de nouveau depuis la board LiveChat.",
                    status,
                )
            }

            status == 503 || error == "ingest_unavailable" -> {
                Failure(Failure.Kind.UNAVAILABLE, "Le serveur LiveChat est momentanément indisponible.", status)
            }

            status == 429 -> {
                Failure(Failure.Kind.BUSY, "Trop d’envois en même temps. Réessayez dans un instant.", status)
            }

            status == 504 || error == "ingest_timeout" -> {
                Failure(Failure.Kind.UNAVAILABLE, "Le serveur n’a pas pu traiter ce média à temps.", status)
            }

            status >= 500 -> {
                Failure(Failure.Kind.SERVER, "Le serveur LiveChat a rencontré une erreur.", status)
            }

            else -> {
                Failure(Failure.Kind.UNEXPECTED, "Erreur inattendue du serveur LiveChat ($status).", status)
            }
        }
    }

    /** An error answer of `POST /ingest/pair/consume`. */
    fun pairing(
        status: Int,
        body: String,
    ): Failure {
        val error = Json.string(Json.objectOrNull(body), "error") ?: ""
        return when {
            error == "pairing_code_invalid_or_expired" -> {
                Failure(Failure.Kind.PAIRING, "Code invalide ou expiré. Créez-en un nouveau depuis la board LiveChat.", status)
            }

            error == "member_banned" -> {
                Failure(Failure.Kind.PAIRING, "Vous êtes banni de ce serveur LiveChat.", status)
            }

            error == "pairing_code_scope_mismatch" -> {
                Failure(Failure.Kind.PAIRING, "Ce code ne permet pas d’appairer un appareil.", status)
            }

            status == 404 -> {
                Failure(Failure.Kind.PAIRING, "Ce serveur ne propose pas l’appairage. Vérifiez l’adresse.", status)
            }

            status == 429 -> {
                Failure(Failure.Kind.BUSY, "Trop d’essais. Réessayez dans quelques minutes.", status)
            }

            else -> {
                http(status, body)
            }
        }
    }

    /** The `error` object of a `failed` ingestion. */
    fun ingestion(error: JsonObject?): Failure =
        when (Json.string(error, "code")) {
            "media_ingestion_failed" -> media(Json.string(error, "mediaCode"), null)
            "ingest_unavailable" -> Failure(Failure.Kind.UNAVAILABLE, "Le serveur LiveChat est momentanément indisponible.")
            else -> Failure(Failure.Kind.SERVER, "Le serveur LiveChat n’a pas pu traiter ce média.")
        }

    private fun media(
        code: String?,
        status: Int?,
    ): Failure = Failure(Failure.Kind.MEDIA, mediaMessages[code] ?: DEFAULT_MEDIA_MESSAGE, status, code)
}
