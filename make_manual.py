"""Generate the ChunkEncoder user manual as separate single-column PDFs (Italian / English)."""
import os
from fpdf import FPDF


def pick(*candidates):
    for c in candidates:
        if os.path.exists(c):
            return c
    return None


REG = pick(
    r"C:/Windows/Fonts/segoeui.ttf",
    r"/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
)
BOLD = pick(
    r"C:/Windows/Fonts/segoeuib.ttf",
    r"/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
)
MONO = pick(
    r"C:/Windows/Fonts/consola.ttf",
    r"C:/Windows/Fonts/consolas.ttf",
    r"/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
)
USE_TTF = REG is not None and BOLD is not None

F_REG = "SUI" if USE_TTF else "Helvetica"
F_MONO = "MONO" if MONO else "Helvetica"

JSON_EXAMPLE = """{
  "format_idx": 0,
  "encoder_idx": 0,
  "preset_idx": 2,
  "workers": 0,
  "metric_idx": 0,
  "target_quality": 94.0,
  "film_grain_mode": "Auto",
  "film_grain_level": 8,
  "ten_bit": true,
  "floor_enabled": false,
  "floor_pct": 60.0,
  "theme": "auto",
  "batch_output_dir": "",
  "add_av1_suffix": false,
  "skip_existing": true,
  "save_log": false,
  "hide_ffmpeg_cmds": false,
  "audio_codec_idx": 0
}"""

# Each cell is one inseparable block: (kind, italian, english).
# kind in {"h","p","opt","code"}. A "\n" inside p/code text is a hard line break.
# For "opt", the first line before the first "\n" is rendered as a bold label and
# everything after it is rendered as normal description text.
CELLS = [
    ("h", "1. Panoramica", "1. Overview"),
    ("p",
     "ChunkEncoder è un'applicazione desktop che codifica video in AV1 con controllo della qualità percepiva, impostato tramite una soglia numerica (70-99). A differenza di una codifica a CRF fisso, che applica la stessa compressione a tutte le scene indipendentemente dal contenuto, il sorgente viene suddiviso automaticamente in scene e ciascuna scena viene codificata in modo indipendente in un loop chiuso: ogni tentativo viene verificato contro la qualità richiesta misurando la metrica percettiva scelta (VMAF, XPSNR o SSIM) su due dimensioni, la media e il p5 (percentile 5, caso peggiore). Questo evita di sprecare bit sulle scene semplici o piatte, che con un CRF fisso verrebbero comunque codificate ad alta qualità, proteggendo al contempo le scene con moto complesso, dettagli o grana che richiedono più dati per mantenere la stessa qualità percepita.",
     "ChunkEncoder is a desktop application that encodes video to AV1 with perceptual-quality control set through a numeric target (70-99). Unlike a content-blind fixed-CRF encode, which applies the same compression to every scene regardless of its content, the source is automatically split into scenes and each scene is encoded independently in a closed loop: every attempt is verified against the requested quality by measuring the chosen perceptual metric (VMAF, XPSNR or SSIM) on two dimensions, the mean and the p5 (5th percentile, worst case). This avoids wasting bits on simple or flat scenes, which a fixed CRF would still encode at high quality, while protecting scenes with complex motion, detail or grain that need more data to preserve the same perceived quality."),
    ("p",
     "Il flusso di lavoro si compone di tre fasi. (1) Analisi del sorgente: rilevamento delle scene dal segnale di scena, calcolo della complessità per scena e analisi del rumore, per assegnare un CRF iniziale appropriato. (2) Codifica per-scena ottimizzata: estrazione rapida dei keyframe di riferimento in due fasi (con fallback automatico a seek esatto quando vengono rilevate discontinuità PTS nel sorgente o misallineamenti con VMAF basso), seguita dall'encoding in loop chiuso eseguito in parallelo da più worker. (3) Aggregazione e giunzione: la qualità finale è calcolata come media pesata per frame/durata direttamente dai chunk verificati, senza una verifica ridondante sull'intero file; i segmenti vengono giunti tramite un demuxer concat che gestisce nomi contenenti apostrofi o altri caratteri speciali; il risultato viene remuxato nel contenitore richiesto e viene generato un rapporto dettagliato.",
     "The workflow has three phases. (1) Source analysis: scene detection from the scene signal, per-scene complexity calculation and noise analysis, to assign an appropriate initial CRF. (2) Optimized per-scene encoding: fast two-stage keyframe reference extraction (with an automatic exact-seek fallback when the source has PTS discontinuities or low-VMAF misalignments are detected), followed by closed-loop encoding run in parallel by multiple workers. (3) Aggregation and joining: the final quality is computed as a frame/duration-weighted average directly from the verified chunks, without a redundant whole-file verification; the segments are joined through a concat demuxer that handles names containing apostrophes or other special characters; the result is remuxed into the requested container and a detailed report is generated."),

    ("h", "2. Interfaccia grafica", "2. Graphical interface"),
    ("p",
     "L'applicazione presenta un pannello di controllo (sorgente, output e parametri), un pannello coda (file da codificare) e una console che mostra in tempo reale il log e lo stato di avanzamento. I parametri sono salvati automaticamente in settings.json accanto all'eseguibile.",
     "The application shows a control panel (source, output, parameters), a queue panel (files to encode), and a console that displays the log and progress in real time. Parameters are saved automatically to settings.json next to the executable."),
    ("opt",
     "Source video\nPercorso del file video da codificare (modalità di codifica singola). Il pulsante Browse... apre la selezione file.",
     "Source video\nPath of the video file to encode (single-encoding mode). The Browse... button opens the file picker."),
    ("opt",
     "Output file\nNome e percorso dell'output. Con Auto-name attivo, il nome è generato come <name>_av1.<extension> preservando il contenitore della sorgente; altrimenti segue il formato selezionato.",
     "Output file\nName and path of the output. With Auto-name enabled, the name is generated as <name>_av1.<extension>, preserving the source container; otherwise it follows the selected format."),
    ("opt",
     "Format\nContenitore di output: mp4, mkv, webm o m4v. Default: mantenere il contenitore della sorgente.",
     "Format\nOutput container: mp4, mkv, webm or m4v. Default: keep the source container."),
    ("opt",
     "Encoder\nCodificatore AV1 da usare. Le opzioni disponibili sono elencate nella sezione 'Codificatori disponibili'.",
      "Encoder\nAV1 encoder to use. The available options are listed in the 'Available encoders' section."),
    ("opt",
      "Audio\nGestione del flusso audio non-video nel output: Copy (mantiene il codec della sorgente) oppure Opus 128k / Opus 96k (ricodifica in Opus al bitrate indicato).",
      "Audio\nHow the non-video stream is handled in the output: Copy (keep the source codec) or re-encode to Opus at a fixed bitrate (128k or 96k)."),
    ("opt",
      "Preset\nLivello di velocità/qualità del codificatore: 7 tier — Slow (migliore), Quality, Balanced (default), Medium, Fast, Very Fast, Ultra Fast (più veloce). Il preset influisce principalmente sulla velocità ed efficienza della codifica, non sulla qualità finale (che è determinata dal CRF in loop chiuso); ogni tier è mappato al flag nativo di velocità del rispettivo codificatore. Gli encoder senza argumento preset non sono coinvolti.",
      "Preset\nEncoder speed/quality level: 7 tiers — Slow (best), Quality, Balanced (default), Medium, Fast, Very Fast, Ultra Fast (faster). Preset mainly affects encode speed and efficiency, not final quality (the closed-loop CRF drives quality); each tier maps to the native speed flag of its encoder. Encoders without a preset argument are unaffected."),
    ("opt",
      "Workers\nNumero di worker paralleli (Auto, 1, 2, 3, 4, 6 o 8). Auto sceglie il numero ottimale in base ai thread CPU e alla risoluzione del video. Più worker aumentano il throughput sulla CPU.",
      "Workers\nNumber of parallel workers (Auto, 1, 2, 3, 4, 6 or 8). Auto selects the optimal count based on CPU threads and video resolution. More workers increase CPU throughput."),
    ("opt",
     "Film grain\nOff: nessuno; Auto (ISO): stimato per scena dall'analisi del rumore; Fixed: livello fisso (1-35) selezionabile con lo slider Grain level. Vedi sezione 5 per i dettagli della calibrazione.",
     "Film grain\nOff: none; Auto (ISO): estimated per scene from noise analysis; Fixed: fixed level (1-35), selectable via the Grain level slider. See section 5 for calibration details."),
    ("opt",
     "10-bit\nAbilita la codifica 10-bit (yuv420p10le, 1024 livelli per canale) invece dell'8-bit (yuv420p, 256 livelli per canale) — 4x più gradazioni, che riducono il banding nei cieli/pell skin e sono richiesti per l'HDR. Default: abilitato.",
     "10-bit\nEnables 10-bit encoding (yuv420p10le, 1024 levels per channel) instead of 8-bit (yuv420p, 256 levels per channel) — 4x more gradations, which reduces gradient banding in skies/skins and is required for HDR. Default: enabled."),
    ("opt",
     "Metric\nMetrica di qualità percepiva usata per la verifica: VMAF (predefinita), XPSNR o SSIM. Rilevata automaticamente all'avvio se disponibile. Tutti i punteggi sono su scala 0-100 (più alto = migliore).",
     "Metric\nPerceptual quality metric used for verification: VMAF (default), XPSNR or SSIM. Auto-detected at startup when available. All scores are on a 0-100 scale (higher = better)."),
    ("opt",
     "Target quality\nQualità target su scala 70.0-99.0. Valori più alti = maggiore qualità (e bitrate). Livelli: >=90 Alto, >=85 Medio, altrimenti Basso. La qualità target viene mappata in un CRF iniziale (vedi sezione 4).",
     "Target quality\nTarget quality on the 70.0-99.0 scale. Higher values = higher quality (and bitrate). Tiers: >=90 High, >=85 Medium, otherwise Low. The target maps to an initial CRF (see section 4)."),
    ("opt",
      "Min bitrate\nFloor del bitrate minimo come percentuale del bitrate medio della sorgente (min_bitrate_fraction = floor_pct / 100). Impedisce di comprimere eccessivamente contenuti semplici: l'output non scende al di sotto di quella frazione. Attivato col checkbox 'Min bitrate'; il cursore percentuale (10-100%) è mostrato accanto e abilitato solo quando il checkbox è attivo. Default: disabilitato.",
      "Min bitrate\nMinimum-bitrate floor as a percentage of the source average bitrate (min_bitrate_fraction = floor_pct / 100). It prevents over-compressing simple content so the output never drops below that fraction. Enabled via the 'Min bitrate' checkbox; the percentage slider (10-100%) is shown next to it and only enabled while the checkbox is checked. Default: disabled."),
    ("opt",
      "Save log\nSalva il log completo dell'operazione in un file <output>.log accanto all'output generato.",
      "Save log\nWrites the full job log to an <output>.log file next to the generated output."),
    ("opt",
      "Hide FFmpeg cmds\nFiltra le righe dei comandi ffmpeg/ffprobe dalla view della console, mostrando solo i messaggi di log.",
      "Hide FFmpeg cmds\nFilters raw ffmpeg/ffprobe command lines off the console view, showing only the log messages."),
    ("opt",
      "Theme\nCambia il tema dell'applicazione dal toolbar della console. 'Auto' segue la preferenza di colore del sistema operativo; 'Dark' e 'Light' forzano rispettivamente il tema scuro o chiaro. Il pulsante cicla Auto -> Dark -> Light -> Auto.",
      "Theme\nChanges the application theme from the console toolbar. 'Auto' follows the operating system's color preference; 'Dark' and 'Light' force the dark or light theme respectively. The button cycles Auto -> Dark -> Light -> Auto."),
    ("h", "Codificatori disponibili", "Available encoders"),
    ("opt", "SVT-AV1 (software)\nCodificatore software AV1 di riferimento; migliore qualità per bit.",
     "SVT-AV1 (software)\nReference-quality software AV1 encoder; best quality per bit."),
    ("opt", "RaV1e (software)\nCodificatore software AV1 basato su Rust; veloce e buona qualità.",
     "RaV1e (software)\nRust-based software AV1 encoder; fast, good quality."),
    ("opt", "AOM AV1 (software)\nCodificatore di riferimento AOM ufficiale; qualità molto alta ma lento.",
     "AOM AV1 (software)\nOfficial AOM reference encoder; very high quality but slow."),
    ("opt", "NVENC (GPU NVIDIA)\nCodifica AV1 hardware NVIDIA; il più veloce su GPU RTX.",
     "NVENC (NVIDIA GPU)\nNVIDIA hardware AV1 encode; fastest on RTX GPUs."),
    ("opt", "QSV (GPU/CPU Intel)\nCodifica AV1 hardware via Intel Quick Sync.",
     "QSV (Intel GPU/CPU)\nIntel Quick Sync hardware AV1 encode."),
    ("opt", "AMF (GPU AMD)\nCodifica AV1 hardware via AMD Advanced Media Framework.",
     "AMF (AMD GPU)\nAMD Advanced Media Framework hardware AV1 encode."),
    ("opt", "D3D12VA (GPU)\nPercorso hardware di codifica/decodifica D3D12 video su Windows.",
     "D3D12VA (GPU)\nWindows D3D12 Video hardware decode/encode path."),
    ("opt", "MediaFoundation\nCodifica AV1 hardware via Windows Media Foundation.",
     "MediaFoundation\nWindows Media Foundation AV1 hardware encode."),
    ("opt", "VAAPI (GPU)\nCodifica AV1 hardware su Linux tramite VAAPI.",
     "VAAPI (GPU)\nLinux VAAPI hardware AV1 encode."),
    ("opt", "Vulkan (GPU)\nCodifica video AV1 cross-platform tramite Vulkan.",
     "Vulkan (GPU)\nCross-platform Vulkan video encode."),

    ("h", "3. Flusso di lavoro", "3. Workflow"),
    ("opt",
     "Analisi\nIl sorgente viene analizzato; le scene vengono rilevate dal segnale di scena e la complessità per scena calcolata per assegnare un CRF iniziale.",
     "Analysis\nThe source is analyzed; scenes are detected from the scene signal and per-scene complexity is computed to assign an initial CRF."),
    ("opt",
     "Codifica per-scena\nOgni scena viene codificata in modo indipendente come chunk e verificata contro la qualità target. Se non raggiunta, i retry abbassano il CRF (dati maggiori) in modo adattivo, fino a 6 retry (al massimo 7 tentativi totali) o al CRF floor (14). Il passo di retry è adattivo (1-4 punti CRF in base alla distanza dal target); se un passo supererebbe il target, si torna a un passo fisso di 2.0. Il tentativo migliore (punteggio più alto) viene conservato.",
     "Per-scene encoding\nEach scene is encoded independently as a chunk and verified against the target quality. If not met, retries lower the CRF (more data) adaptively, up to 6 retries (at most 7 attempts total) or until the CRF floor of 14 is reached. The retry step is adaptive (1-4 CRF points based on how far the result is from the target); if a step would overshoot the target, it falls back to a fixed 2.0 step. The best attempt (highest score) is kept."),
    ("opt",
     "Giunzione e remux\nI segmenti sono giunti in un unico file, poi remuxati nel contenitore selezionato (mp4/mkv/webm/m4v). I sottotitoli preservano il container originale quando possibile, con fallback graduale (video+audio+sottotitoli -> video+audio -> video-only).",
     "Join & remux\nSegments are joined into a single file, then remuxed into the selected container (mp4/mkv/webm/m4v). Subtitles preserve the original container when possible, with gradual fallback (video+audio+subtitle -> video+audio -> video-only)."),
    ("opt",
      "Rapporto\nViene generato un file testo del rapporto (<name>_report.txt) accanto all'output. Oltre a codec, risoluzione, fps, bitrate, codificatore, passaggi e qualità misurata, ora include: il timestamp in UTC; le impostazioni effettivamente applicate alla job (ten-bit, worker, frazione di bitrate minimo, modalità di grain, codec audio, durata di esecuzione); le dimensioni di input/output e il rapporto di compressione; la distribuzione del bitrate di output per chunk; e le statistiche per chunk su CRF usato, retry e granularità cinematografica.",
      "Report\nA text report (<name>_report.txt) is generated next to the output. Besides codec, resolution, fps, bitrate, encoder, passes, and measured quality, it now includes: the UTC timestamp; the settings actually applied to the job (ten-bit, workers, min-bitrate fraction, film-grain mode, audio codec, elapsed time); the input/output sizes and compression ratio; the per-chunk output-bitrate distribution; and per-chunk statistics on the CRF used, retries, and film grain."),
    ("h", "4. Controllo della qualità", "4. Quality control"),
    ("p",
     "Ogni scena viene verificata misurando la metrica percettiva (VMAF, XPSNR o SSIM) sull'output rispetto al sorgente, calcolando sia il valore medio sia il p5 (percentile 5, caso peggiore). Un attempt è accettato quando la media è >= target e il p5 è >= target. Nel primo attempt la tolleranza sulla media è rilassata di 0.40 punti se il target è < 96, altrimenti di 0.25. Tutti i punteggi sono su scala 0-100.",
     "Each scene is verified by measuring the perceptual metric (VMAF, XPSNR or SSIM) on the output against the source, computing both the mean and the p5 (5th percentile, worst case). An attempt is accepted when the mean is at or above the target AND the p5 is at or above the target. On the first attempt the mean tolerance is relaxed by 0.40 points if the target is below 96, else by 0.25. All scores are on a 0-100 scale."),
    ("p",
     "Il loop chiuso abbassa il CRF (cioè aggiunge dati) ad ogni retry finché non raggiunge il target, fino a un massimo di 6 retry (al più 7 tentativi totali) oppure al CRF floor di 14. Il floor a CRF 14 corrisponde a una compressione quasi lossless: su frame molto complessi o problematici, scendere ulteriormente sotto 14 gonfierebbe il bitrate oltre quello del sorgente senza un miglioramento percepibile significativo, quindi il loop si ferma lì conservando comunque l'attempt migliore (il punteggio più alto). Limitare i retry evita loop infiniti sui frame più difficili.",
     "The closed loop lowers the CRF (i.e. increases data) on every retry until it reaches the target, up to a maximum of 6 retries (at most 7 attempts in total) or the CRF floor of 14. A floor at CRF 14 corresponds to near-lossless compression: on very complex or pathological frames, going further below 14 would inflate the bitrate beyond that of the source without any meaningful perceived improvement, so the loop stops there while still keeping the best attempt (highest score). Capping the retries prevents infinite loops on the hardest frames."),
    ("p",
     "La soglia sul p5 è adattiva: si amplia a target - 3.5 quando la media supera già il target di almeno 2 punti, altrimenti è target - 0.2 nel primo attempt e target negli altri. Questa regola gestisce il paradosso VMAF delle scene con sfondo nero e testo bianco (codice di coda, fade-to-black): su questi frame anche una variazione di una sola gradazione di luminanza fa crollare il p5 della metrica anche se la qualità visiva percepita resta invariata; senza la soglia adattiva, il loop continuerebbe a ritentare inutilmente e ad alzare il bitrate per frame che in realtà sono perfetti. La condizione media >= target + 2.0 garantisce che il rilassamento sul p5 scatti solo quando l'intero contenuto è già sopra l'obiettivo.",
     "The p5 threshold is adaptive: it widens to target - 3.5 when the mean already exceeds the target by at least 2 points, otherwise it is target - 0.2 on the first attempt and target on subsequent attempts. This rule handles the VMAF black-screen / white-text paradox (end-credits, fade-to-black): on such frames even a one-step luma change drops the metric's p5 even though perceived visual quality stays unchanged; without the adaptive threshold the loop would keep retrying pointlessly and inflate the bitrate for frames that are actually perfect. The mean >= target + 2.0 condition ensures the p5 relaxation only kicks in once the whole content is already above target."),
    ("p",
     "La qualità target viene mappata in un CRF tramite quality_to_crf(q) = (60.0 - q * 0.3) clamped tra 14 e 52, arrotondato intero. Qualità target più alte -> CRF più bassi (meno compressione): 99 -> CRF 30, 90 -> CRF 33, 85 -> CRF 34, 70 -> CRF 39. Il CRF non è uniforme: i CRF per scena sono derivati dalla complessità del contenuto (bitrate + segnali di complessità), quindi le scene complesse partono da un CRF più alto rispetto a quelle piatte. Il CRF iniziale è solo uno warm-start; il loop chiuso lo aggiusta.",
     "The target quality maps to a CRF via quality_to_crf(q) = (60.0 - q * 0.3) clamped to 14-52, truncated to an integer. Higher targets -> lower CRF (less compression): 99 -> CRF 30, 90 -> CRF 33, 85 -> CRF 34, 70 -> CRF 39. The CRF is not flat: per-scene CRFs are derived from content complexity (bitrate + complexity signals), so complex scenes start at a higher CRF than flat ones. The initial CRF is only a warm-start; the closed loop adjusts it."),
    ("p",
      "Quando la scena presenta un elevato livello di grano pellicola (grain >= 15) insieme a un target di qualità alto (>= 94.0), il CRF di warm-start iniziale viene abbassato di 3 punti (o di 4 punti quando il grain è molto elevato, >= 22, e il target è ancora più alto, >= 95.0), con clamp al floor di CRF 14. Questo fa partire il loop chiuso da una compressione più vicina al lossless, riducendo i retry su scene molto rumorose. Quando grain < 15 o target < 94.0 il CRF iniziale resta invariato.",
      "When a scene carries a high film-grain level (grain >= 15) together with a high quality target (>= 94.0), the initial warm-start CRF is lowered by 3 points (or by 4 points when the grain is very heavy, >= 22, and the target is even higher, >= 95.0), clamped to the CRF 14 floor. This makes the closed loop start closer to lossless and burn fewer retries on very noisy scenes. When grain < 15 or target < 94.0 the initial CRF is left unchanged."),
    ("p",
     "Il floor di bitrate (se abilitato) impedisce di comprimere eccessivamente contenuti semplici o a basso dettaglio: l'output non scende al di sotto della percentuale impostata del bitrate medio del sorgente (min_bitrate_fraction = floor_pct / 100). Utile da abilitare quando si vogliono evitare artefatti su gradienti scuri, animazione pulita o altre scene a bassa varianza che altrimenti verrebbero compressi troppo; non va abilitato se il contenuto è già complesso e si vuole il massimo rapporto di compressione.",
     "The bitrate floor (when enabled) prevents over-compressing simple or low-detail content: the output does not drop below the set percentage of the source average bitrate (min_bitrate_fraction = floor_pct / 100). It is useful to enable when you want to avoid artifacts on dark gradients, clean animation or other low-variance scenes that would otherwise be compressed too much; do not enable it when the content is already complex and you want the maximum compression ratio."),

    ("h", "5. Grano pellicola", "5. Film grain"),
    ("p",
     "L'opzione Film grain aggiunge sintetizzazione di noise alla codifica SVT-AV1. In modo Auto (ISO), il livello di grano viene stimato per scena dall'analisi del rumore e applicato dinamicamente per scena. In modo Fixed, un livello costante (1-35) viene usato per tutte le scene. Off disattiva la sintesi.",
     "The Film grain option adds noise synthesis to the SVT-AV1 encoding. In Auto (ISO) mode, the grain level is estimated per scene from noise analysis and applied dynamically per scene. In Fixed mode, a constant level (1-35) is used for all scenes. Off disables synthesis."),
    ("p",
     "Calibrazione (modo Auto): il livello è stimato dal livello di rumore misurato via SSIM rispetto a una copia sfocata (Gaussian blur) del frame. Bande di calibrazione: rumore < 0.25 -> livello 0; 0.25-0.55 -> livello 4-8; 0.55-1.10 -> livello 10-18; >= 1.10 -> livello 20-35 (capped a 35).",
     "Calibration (Auto mode): the level is estimated from the noise level measured via SSIM against a Gaussian-blurred copy of the frame. Calibration bands: noise < 0.25 -> level 0; 0.25-0.55 -> level 4-8; 0.55-1.10 -> level 10-18; >= 1.10 -> level 20-35 (capped at 35)."),

    ("h", "6. Coda in batch", "6. Batch queue"),
    ("p",
     "Si possono aggiungere più file/video (file o cartelle, con scansione ricorsiva) alla coda. I file video riconosciuti sono: mp4, mkv, webm, m4v, mov, avi, ts, mts, wmv, flv. I file già codificati (*_av1.*) vengono esclusi automaticamente. Le cartelle vengono attraversate ricorsivamente; i sottodirectory vengono preservati nell'output quando è impostato un output directory di batch.",
     "You can add multiple files/videos (files or folders, with recursive scanning) to the queue. Recognized video files are: mp4, mkv, webm, m4v, mov, avi, ts, mts, wmv, flv. Already-encoded files (*_av1.*) are automatically excluded. Folders are scanned recursively and subfolders are preserved in the output when a batch output directory is set."),
    ("p",
      "Lo stato della coda viene salvato in queue_state.json accanto all'eseguibile e ripristinato al riavvio; gli elementi 'Running' tornano in 'Pending'.",
      "Queue state is saved to queue_state.json next to the executable and restored on restart; 'Running' items return to 'Pending'."),
    ("opt",
      "Stop after current file\nInterrompe la coda una volta completato il file attualmente in elaborazione; gli elementi rimanenti restano in coda e possono essere ripresi successivamente.",
      "Stop after current file\nPauses the queue once the file currently being processed completes; remaining items stay in the queue and can be resumed later."),

    ("h", "7. Nominazione dell'output", "7. Output naming"),
    ("p",
      "Il nome dell'output generato automaticamente dipende dall'opzione 'Add .av1 suffix' (campo add_av1_suffix, default falso). Attivata, il file viene nominato <nome_sorgente>_av1.<contenitore> (es. video.av1.mp4); disabilitata, il nome è <nome_sorgente>.<contenitore> (es. video.mp4).",
      "The auto-generated output name depends on the 'Add .av1 suffix' option (field add_av1_suffix, default false). When enabled, the file is named <source_name>_av1.<container> (e.g. video.av1.mp4); when disabled, the name is <source_name>.<container> (e.g. video.mp4)."),
    ("h", "8. Uso dalla riga di comando", "8. Command-line usage"),
    ("p",
     "Per eseguire l'applicazione senza GUI usare --cli. Tutte le opzioni omesse vengono ereditate da settings.json. Codici di uscita: 0 = tutti riusciti, 1 = errore o cancellazione.",
     "To run the application without GUI use --cli. All unspecified options inherit defaults from settings.json. Exit codes: 0 = all successful, 1 = error or cancellation."),
    ("opt", "-i, --input <PATH>\nFile video o cartella (scansione ricorsiva); ripetibile. Gli argomenti posizionali sono anche trattati come input.",
     "-i, --input <PATH>\nVideo file or directory (recursive scan); repeatable. Positional arguments are also treated as inputs."),
    ("opt", "-o, --output <PATH>\nUn unico file output (per un solo input), oppure la cartella di output di batch se l'input è una cartella o più file.",
     "-o, --output <PATH>\nSingle output file (for one input), or the batch output directory when the input is a directory or multiple files."),
    ("opt", "--resume\nContinua la coda persistente (queue_state.json accanto all'eseguibile).",
     "--resume\nContinue the persisted queue (queue_state.json next to the executable)."),
    ("opt", "--format <mp4|mkv|webm|m4v>\nContenitore di output (default: preservare il contenitore della sorgente).",
     "--format <mp4|mkv|webm|m4v>\nOutput container (default: keep the source container)."),
    ("opt", "--encoder <...>\nCodificatore (default: da settings.json).",
     "--encoder <...>\nEncoder (default: from settings.json)."),
    ("opt", "--preset <0..6|Slow|Quality|Balanced|Medium|Fast|Very Fast|Ultra Fast>\nPreset del codificatore: indice 0-6 oppure etichetta del tier (default: da settings.json).",
      "--preset <0..6|Slow|Quality|Balanced|Medium|Fast|Very Fast|Ultra Fast>\nEncoder preset: tier index 0-6 or tier label (default: from settings.json)."),
    ("opt", "--target <FLOAT>\nQualità target, 70.0-99.0 (default: da settings.json).",
     "--target <FLOAT>\nTarget quality, 70.0-99.0 (default: from settings.json)."),
    ("opt", "--metric <vmaf|xpsnr|ssim>\nMetrica di qualità (default: da settings.json).",
     "--metric <vmaf|xpsnr|ssim>\nQuality metric (default: from settings.json)."),
    ("opt", "--floor <PCT>\nFloor minimo percentuale del bitrate (abilita floor; default: da settings.json).",
     "--floor <PCT>\nMinimum bitrate floor percent (enables floor; default: from settings.json)."),
    ("opt", "--workers <N>\nWorker paralleli: auto o un numero tra 1 e 8 (auto = scelto automaticamente in base a CPU e risoluzione; default: da settings.json).",
      "--workers <N>\nParallel workers: auto or a number between 1 and 8 (auto = selected automatically based on CPU and resolution; default: from settings.json)."),
    ("opt", "--film-grain <N>\nLivello fisso di film grain N (0 disattiva, gamma 1-35).",
     "--film-grain <N>\nFixed film-grain level of N (0 disables, range 1-35)."),
    ("opt", "--10bit / --8bit\nForza codifica 10-bit (yuv420p10le) o 8-bit (yuv420p).",
     "--10bit / --8bit\nForce 10-bit (yuv420p10le) or 8-bit (yuv420p) encoding."),
    ("opt", "--no-av1-suffix\nNon aggiungere il suffisso _av1 al nome di output auto-generato.",
     "--no-av1-suffix\nDo not append the _av1 suffix to auto-generated output names."),
    ("opt", "--no-skip-existing\nRe-codifica anche se l'output esiste già.",
     "--no-skip-existing\nRe-encode even if the output file already exists."),
    ("opt", "-h, --help\nMostra questa aiuto e esce.",
     "-h, --help\nShow this help and exit."),
    ("h", "Esempi", "Examples"),
    ("code", "chunk-encoder --cli -i video.mp4 -o out.mp4", "chunk-encoder --cli -i video.mp4 -o out.mp4"),
    ("code", "chunk-encoder --cli -i ./videos -o ./encoded --encoder libsvtav1 --preset fast --target 90", "chunk-encoder --cli -i ./videos -o ./encoded --encoder libsvtav1 --preset fast --target 90"),
    ("code", "chunk-encoder --cli --resume --no-skip-existing", "chunk-encoder --cli --resume --no-skip-existing"),

    ("h", "9. Impostazioni (settings.json)", "9. Settings (settings.json)"),
    ("p", "Le impostazioni sono salvate in settings.json accanto all'eseguibile. I campi sono:",
     "Settings are saved in settings.json next to the executable. The fields are:"),
    ("opt", "format_idx\nIndice del contenitore (0=mp4, 1=mkv, 2=webm, 3=m4v). Default: 0 (mp4).",
     "format_idx\nContainer index (0=mp4, 1=mkv, 2=webm, 3=m4v). Default: 0 (mp4)."),
    ("opt", "encoder_idx\nIndice del codificatore nella lista (vedi 'Codificatori disponibili').",
     "encoder_idx\nEncoder index in the list (see 'Available encoders')."),
    ("opt", "preset_idx\nIndice del preset tra 0 e 6 (0=Slow, 1=Quality, 2=Balanced, 3=Medium, 4=Fast, 5=Very Fast, 6=Ultra Fast). Default: 2 (Balanced).",
      "preset_idx\nPreset index from 0 to 6 (0=Slow, 1=Quality, 2=Balanced, 3=Medium, 4=Fast, 5=Very Fast, 6=Ultra Fast). Default: 2 (Balanced)."),
    ("opt", "workers\nNumero di worker paralleli: 0 = Auto (scelto automaticamente in base ai thread CPU e alla risoluzione), oppure un valore fisso tra 1 e 8. Default: Auto.",
      "workers\nNumber of parallel workers: 0 = Auto (selected automatically based on CPU threads and video resolution), or a fixed value between 1 and 8. Default: Auto."),
    ("opt", "metric_idx\nIndice della metrica (0=VMAF, 1=XPSNR, 2=SSIM). Default: rilevata automaticamente.",
     "metric_idx\nMetric index (0=VMAF, 1=XPSNR, 2=SSIM). Default: auto-detected."),
    ("opt", "target_quality\nQualità target (70-99, default 94.0).",
     "target_quality\nTarget quality (70-99, default 94.0)."),
    ("opt", "film_grain_mode\nModo film grain: \"Auto\" (default), \"Off\", o {\"Fixed\": N}.",
     "film_grain_mode\nFilm grain mode: \"Auto\" (default), \"Off\", or {\"Fixed\": N}."),
    ("opt", "film_grain_level\nLivello fisso di film grain (1-35, default 8).",
     "film_grain_level\nFixed film grain level (1-35, default 8)."),
    ("opt", "ten_bit\n10-bit (default true).",
     "ten_bit\n10-bit (default true)."),
    ("opt", "floor_enabled\nFloor abilitato (default false).",
     "floor_enabled\nFloor enabled (default false)."),
    ("opt", "floor_pct\nFloor percentuale (10-100, default 60.0).",
     "floor_pct\nFloor percent (10-100, default 60.0)."),
    ("opt", "theme\nTema dell'interfaccia: \"auto\" (segue il sistema operativo), \"dark\" o \"light\". Default: \"auto\".",
      "theme\nInterface theme: \"auto\" (follows the OS), \"dark\", or \"light\". Default: \"auto\"."),
    ("opt", "batch_output_dir\nCartella di output di batch.",
     "batch_output_dir\nBatch output directory."),
    ("opt", "add_av1_suffix\nAggiunge il suffisso _av1 al nome di output auto-generato (default false).",
      "add_av1_suffix\nAdd the _av1 suffix to the auto-generated output name (default false)."),
    ("opt", "skip_existing\nSalta se l'output esiste già (default true).",
      "skip_existing\nSkip if the output file already exists (default true)."),
    ("opt", "save_log\nSalva il log completo dell'operazione in <output>.log (default false).",
      "save_log\nSave the full job log to <output>.log (default false)."),
    ("opt", "hide_ffmpeg_cmds\nFiltra i comandi ffmpeg/ffprobe dalla view della console (default false).",
      "hide_ffmpeg_cmds\nFilter ffmpeg/ffprobe command lines off the console view (default false)."),
    ("opt", "audio_codec_idx\nIndice del codec audio nel remux (0=Copy, 1=Opus 128k, 2=Opus 96k). Default: 0 (Copy).",
      "audio_codec_idx\nIndex of the audio codec for remuxing (0=Copy, 1=Opus 128k, 2=Opus 96k). Default: 0 (Copy)."),
    ("code", JSON_EXAMPLE, JSON_EXAMPLE),
]


def main(lang, out_path):
    pdf = FPDF(unit="pt", format="A4")
    if USE_TTF:
        pdf.add_font(F_REG, "", REG)
        pdf.add_font(F_REG, "B", BOLD)
    if MONO:
        pdf.add_font(F_MONO, "", MONO)

    MARGIN = float(os.environ.get("MANUAL_MARGIN", "30"))
    content_w = pdf.w - 2 * MARGIN
    top = 18.0
    bottom = pdf.h - 18.0

    pdf.add_page()
    pdf.set_xy(MARGIN, top)
    pdf.set_font(F_REG, "B", 16)
    pdf.multi_cell(w=content_w, text="ChunkEncoder", align="L")
    pdf.set_xy(MARGIN, pdf.y)
    pdf.set_font(F_REG, "", 10)
    pdf.multi_cell(w=content_w, text="Manuale d'uso" if lang == "it" else "User manual", align="L")
    pdf.set_xy(MARGIN, pdf.y)
    pdf.set_font(F_REG, "", 9)
    pdf.multi_cell(w=content_w, text="Versione 0.82" if lang == "it" else "Version 0.82", align="L")
    y = pdf.y + 6.0

    def est_lines(text, w):
        total = 0
        space_w = pdf.get_string_width(" ")
        for seg in text.split("\n"):
            cur = 0.0
            lines = 1
            for word in seg.split():
                ww = pdf.get_string_width(word)
                if cur == 0:
                    cur = ww
                elif cur + space_w + ww <= w:
                    cur += space_w + ww
                else:
                    lines += 1
                    cur = ww
            total += lines
        return total

    for kind, it, en in CELLS:
        text = it if lang == "it" else en
        if kind == "h":
            fs = 13.0
            gap = 5.0
            pdf.set_font(F_REG, "B", fs)
        elif kind == "code":
            fs = 8.5
            gap = 4.0
            pdf.set_font(F_MONO, "", fs)
        else:
            fs = 10.0
            gap = 3.5
            pdf.set_font(F_REG, "", fs)

        h = est_lines(text, content_w) * fs
        reserve = fs
        if y + h > bottom - reserve:
            pdf.add_page()
            y = top
        pdf.set_xy(MARGIN, y)

        if kind == "opt":
            label, _, desc = text.partition("\n")
            pdf.set_font(F_REG, "B", fs)
            pdf.multi_cell(w=content_w, text=label, align="L")
            if desc:
                pdf.set_font(F_REG, "", fs)
                pdf.set_xy(MARGIN, pdf.y)
                pdf.multi_cell(w=content_w, text=desc, align="L")
        else:
            pdf.multi_cell(w=content_w, text=text, align="L")
        y = pdf.y + gap

    pdf.output(out_path)
    print("pages:", len(pdf.pages))
    print("wrote:", out_path)


if __name__ == "__main__":
    main("it", r"G:\av1test\kilo-av1-2\manual-it.pdf")
    main("en", r"G:\av1test\kilo-av1-2\manual-en.pdf")
