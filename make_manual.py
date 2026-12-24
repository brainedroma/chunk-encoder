"""Generate the ChunkEncoder user manual as separate single-column PDFs (Italian / English).

Output paths default to this script's `assets/` directory and are versioned from Cargo.toml
(ChunkEncoder_Manual_v<VER>_IT.pdf / ChunkEncoder_Manual_v<VER>_EN.pdf); stale manuals from
older versions are removed automatically. Pass a directory as the first argument to override
the output directory. The version string is read dynamically from Cargo.toml.
"""
import os
import re
import sys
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

ACCENT = (217, 119, 6)      # app amber, matches the progress fill in Light theme
CODE_BG = (243, 243, 243)   # light gray background for code blocks
DIM = (120, 120, 120)

HERE = os.path.dirname(os.path.abspath(__file__))


def read_version():
    """Read the package version from Cargo.toml next to this script."""
    try:
        with open(os.path.join(HERE, "Cargo.toml"), "r", encoding="utf-8") as f:
            m = re.search(r'(?m)^version\s*=\s*"([^"]+)"', f.read())
        if m:
            v = m.group(1)
            # Render "0.88.0" as the short display form "0.88".
            if v.endswith(".0"):
                v = v[:-2]
            return v
    except OSError:
        pass
    return "?"


VERSION = read_version()

JSON_EXAMPLE = """{
  "format_idx": 0,
  "encoder_idx": 0,
  "preset_idx": 3,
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
  "hide_ffmpeg_cmds": true,
  "audio_codec_idx": 0,
  "stereo_3d_mode": "auto",
  "track_filter": {
    "keep_all": true,
    "langs": [],
    "chapters": true,
    "attachments": true
  }
}"""

# Each cell is one inseparable block: (kind, italian, english).
# kind in {"h","p","opt","code","img"}. A "\n" inside p/code text is a hard line break.
# For "opt", the first line before the first "\n" is rendered as a bold label and
# everything after it is rendered as normal description text.
# For "img", the text is "<path>\n<caption>": the PNG at <path> is embedded at full
# content width with the caption printed below it in small grey text.
CELLS = [
    ("h", "1. Panoramica", "1. Overview"),
    ("p",
     "ChunkEncoder è un'applicazione desktop che codifica video in AV1 con controllo della qualità percepita, impostato tramite una soglia numerica (70-110). A differenza di una codifica a CRF fisso, che applica la stessa compressione a tutte le scene indipendentemente dal contenuto, il sorgente viene suddiviso automaticamente in scene e ciascuna scena viene codificata in modo indipendente in un loop chiuso: ogni tentativo viene verificato contro la qualità richiesta misurando la metrica percettiva scelta (VMAF, XPSNR o SSIM) su due dimensioni, la media e il p5 (percentile 5, caso peggiore). Questo evita di sprecare bit sulle scene semplici o piatte, che con un CRF fisso verrebbero comunque codificate ad alta qualità, proteggendo al contempo le scene con moto complesso, dettagli o grana che richiedono più dati per mantenere la stessa qualità percepita.",
     "ChunkEncoder is a desktop application that encodes video to AV1 with perceptual-quality control set through a numeric target (70-110). Unlike a content-blind fixed-CRF encode, which applies the same compression to every scene regardless of its content, the source is automatically split into scenes and each scene is encoded independently in a closed loop: every attempt is verified against the requested quality by measuring the chosen perceptual metric (VMAF, XPSNR or SSIM) on two dimensions, the mean and the p5 (5th percentile, worst case). This avoids wasting bits on simple or flat scenes, which a fixed CRF would still encode at high quality, while protecting scenes with complex motion, detail or grain that need more data to preserve the same perceived quality."),
    ("p",
     "Il flusso di lavoro si compone di tre fasi. (1) Analisi del sorgente: rilevamento delle scene dal segnale di scena, calcolo della complessità per scena e analisi del rumore, per assegnare un CRF iniziale appropriato. (2) Codifica per-scena ottimizzata: estrazione rapida dei keyframe di riferimento in due fasi (con fallback automatico a seek esatto quando vengono rilevate discontinuità PTS nel sorgente o misallineamenti con VMAF basso), seguita dall'encoding in loop chiuso eseguito in parallelo da più worker. (3) Aggregazione e giunzione: la qualità finale è calcolata come media pesata per frame/durata direttamente dai chunk verificati; come rete di sicurezza finale, l'output giunto viene rimesurato una volta contro il sorgente con lo stesso modello (controllo whole-file, registrato nel log e nel report), così un artefatto di giunzione non passa inosservato; i segmenti vengono giunti tramite un demuxer concat che gestisce nomi contenenti apostrofi o altri caratteri speciali; il risultato viene remuxato nel contenitore richiesto e viene generato un rapporto dettagliato.",
     "The workflow has three phases. (1) Source analysis: scene detection from the scene signal, per-scene complexity calculation and noise analysis, to assign an appropriate initial CRF. (2) Optimized per-scene encoding: fast two-stage keyframe reference extraction (with an automatic exact-seek fallback when the source has PTS discontinuities or low-VMAF misalignments are detected), followed by closed-loop encoding run in parallel by multiple workers. (3) Aggregation and joining: the final quality is computed as a frame/duration-weighted average directly from the verified chunks; as a final safety net the joined output is re-measured once against the source with the same model (whole-file check, logged and reported), so a join artifact cannot slip through unnoticed; the segments are joined through a concat demuxer that handles names containing apostrophes or other special characters; the result is remuxed into the requested container and a detailed report is generated."),
    ("img",
     "assets/manual_chart_quality.png\nMisura reale (modello VMAF v1.0.16, quello che usa l'app) su una clip di 8 secondi tratta da test.m4v (1080x1920): VMAF medio vs dimensione del file per vari CRF con SVT-AV1 preset 8; le linee tratteggiate 'target 80' e 'target 92 (default)' sono due ancore dentro la finestra target dell'app (70-110, dipendente dal modello). La curva è concava: sotto il CRF ~32 ogni punto di VMAF costa sempre più bit. Il loop chiuso di ChunkEncoder si muove lungo questa curva attorno al target scelto, fermandosi appena la qualità viene raggiunta.",
     "Real measurement (VMAF model v1.0.16, the one the app uses) on an 8-second clip from test.m4v (1080x1920): mean VMAF vs file size for several CRF values with SVT-AV1 preset 8; the dashed 'target 80' and 'target 92 (default)' lines are two anchors inside the app's target window (70-110, model-dependent). The curve is concave: below CRF ~32 every extra VMAF point costs progressively more bits. ChunkEncoder's closed loop moves along this curve around the chosen target, stopping as soon as the quality is met."),

    ("h", "2. Interfaccia grafica", "2. Graphical interface"),
    ("p",
     "L'applicazione presenta un pannello di controllo con due card distinte: GLOBAL ENGINE — le impostazioni che valgono per tutta la sessione (Encoder, Workers paralleli, Metric di qualità e 10-bit) — e FILE DEFAULTS — i valori predefiniti applicati a ogni output (Format, Target quality + Min bitrate, Tracks, Film grain, Preset, Audio e 3D Mode). Ogni riga della coda (elementi Pending) può poi sovrascrivere i FILE DEFAULTS individualmente tramite la finestra persistente \"Options…\" (sezione 4). Completano il pannello la riga sorgente/output, la coda batch e una console con log e avanzamento in tempo reale. I parametri sono salvati automaticamente in settings.json accanto all'eseguibile. I file video possono anche essere trascinati sulla finestra: un singolo file con la coda vuota diventa la sorgente; più file (o cartelle) vengono aggiunti alla coda batch.",
     "The application shows a control panel with two distinct cards: GLOBAL ENGINE — the settings that apply to the whole session (Encoder, parallel Workers, quality Metric and 10-bit) — and FILE DEFAULTS — the default values applied to every output (Format, Target quality + Min bitrate, Tracks, Film grain, Preset and 3D Mode). Every queue row (pending items) can then override the FILE DEFAULTS individually through the persistent \"Options…\" window (section 4). The panel is completed by the source/output row, the batch queue and a console showing the log and progress in real time. Parameters are saved automatically to settings.json next to the executable. Video files can also be dragged onto the window: a single file dropped onto an empty queue becomes the source; multiple files (or folders) are appended to the batch queue."),
    ("opt",
     "Source video\nPercorso del file video da codificare (modalità di codifica singola). Il pulsante Browse... apre la selezione file; il pulsante BD Folder... apre la selezione di una cartella Blu-ray (struttura BDMV) — la playlist principale (la più ricca di tracce) viene selezionata automaticamente e compare un selettore \"BD playlist\" per fissarne un'altra (vedi la sezione \"Blu-ray folder (BDMV)\"). In alternativa trascinare il file (o la cartella Blu-ray) sulla finestra.",
     "Source video\nPath of the video file to encode (single-encoding mode). The Browse... button opens the file picker; the BD Folder... button picks a Blu-ray folder (BDMV structure) — the main playlist (the one with the richest track list) is selected automatically and a \"BD playlist\" selector appears to pin another one (see the \"Blu-ray folder (BDMV)\" section). Alternatively drag the file (or the Blu-ray folder) onto the window."),
    ("opt",
     "Output file / Auto-name\nNome e percorso dell'output. Con Auto-name attivo il nome è generato come <nome>.av1.<estensione> quando l'output colliderebbe con la sorgente o quando 'Add .av1 suffix' è attivo; altrimenti <nome>.<estensione> (vedi sezione 7).",
     "Output file / Auto-name\nName and path of the output. With Auto-name enabled the name is generated as <name>.av1.<extension> when the output would collide with the source or when 'Add .av1 suffix' is on; otherwise <name>.<extension> (see section 7)."),
    ("opt",
     "Format\nContenitore di output: Original (default: mantiene il contenitore della sorgente), mp4, mkv, webm o m4v. 'mkv' è consigliato quando la sorgente ha flussi AC3/DTS/ASS/PGS che MP4 non può contenere nativamente.",
     "Format\nOutput container: Original (default: keep the source container), mp4, mkv, webm or m4v. 'mkv' is recommended when the source carries AC3/DTS/ASS/PGS streams that MP4 cannot store natively."),
    ("opt",
     "GLOBAL ENGINE — Encoder\nCodificatore AV1 da usare. Le opzioni disponibili sono elencate nella sezione 'Codificatori disponibili'.",
     "GLOBAL ENGINE — Encoder\nAV1 encoder to use. The available options are listed in the 'Available encoders' section."),
    ("opt",
     "FILE DEFAULTS — Audio\nGestione del flusso audio non-video nell'output: Copy (mantiene il codec della sorgente) oppure ricodifica in Opus a bitrate fisso (128k o 96k).",
     "FILE DEFAULTS — Audio\nHow the non-video audio stream is handled in the output: Copy (keep the source codec) or re-encode to Opus at a fixed bitrate (128k or 96k)."),
    ("opt",
     "FILE DEFAULTS — Preset\nLivello di velocità/efficienza del codificatore: 8 tier — Slow (migliore), Quality, Balanced, Balanced+ (default), Medium, Fast, Very Fast, Ultra Fast (più veloce). Il preset influisce principalmente sulla velocità ed efficienza della codifica, non sulla qualità finale (che è determinata dal CRF in loop chiuso); ogni tier è mappato al flag nativo di velocità del rispettivo codificatore. Gli encoder senza argomento preset non sono coinvolti.",
     "FILE DEFAULTS — Preset\nEncoder speed/efficiency level: 8 tiers — Slow (best), Quality, Balanced, Balanced+ (default), Medium, Fast, Very Fast, Ultra Fast (faster). Preset mainly affects encode speed and efficiency, not final quality (the closed-loop CRF drives quality); each tier maps to the native speed flag of its encoder. Encoders without a preset argument are unaffected."),
    ("img",
     "assets/manual_chart_presets.png\nMisura reale (clip 23s tratta da test.m4v, modello VMAF v1.0.16, qualità percepita costante VMAF 92 — il default dell'app all'epoca della misura, oggi 91 — raggiunta per tier via interpolazione VMAF-CRF), 8 tier incluso Balanced+ (default): tempo di codifica vs dimensione del file. A parità di qualità i tier più lenti comprimono molto di più: Slow produce un file ~2.5x più piccolo di Ultra Fast (3.8 vs 9.8 MB) a ~165x il tempo di codifica (362s vs 2.2s). Nota: per i due tier più lenti il punto a qualità costante cade oltre il soffitto CRF dell'encoder, quindi è tracciato al CRF massimo misurabile.",
     "Real measurement (23s clip from test.m4v, VMAF model v1.0.16, constant perceptual quality VMAF 92 — the app default at measurement time, 91 today — reached per tier by VMAF-CRF interpolation), 8 tiers including Balanced+ (default): encode time vs file size. At equal quality the slower tiers compress much more: Slow yields a ~2.5x smaller file than Ultra Fast (3.8 vs 9.8 MB) at ~165x the encode time (362s vs 2.2s). Note: for the two slowest tiers the equal-quality point lies beyond the encoder CRF ceiling, so they are plotted at the highest measurable CRF."),
    ("code",
     "Mappatura degli 8 tier sui flag nativi (da config.rs):\n"
     "+------------+----------+--------+-----------+-------+------+------+\n"
     "| Tier       | SVT-AV1  | RaV1e  | AOM       | NVENC | QSV  | AMF  |\n"
     "|            | -preset  | -speed | -cpu-used |       |      |      |\n"
     "+------------+----------+--------+-----------+-------+------+------+\n"
     "| Slow       | 0        | 0      | 8         | p7    | p1   | 0    |\n"
     "| Quality    | 2        | 1      | 6         | p6    | p2   | 17   |\n"
     "| Balanced   | 4        | 2      | 5         | p5    | p3   | 33   |\n"
     "| Balanced+  | 5        | 3      | 4         | p4    | p4   | 42   |\n"
     "| Medium     | 6        | 4      | 4         | p4    | p4   | 50   |\n"
     "| Fast       | 8        | 6      | 3         | p3    | p5   | 67   |\n"
     "| Very Fast  | 10       | 8      | 2         | p2    | p6   | 83   |\n"
     "| Ultra Fast | 12       | 10     | 0         | p1    | p7   | 100  |\n"
     "+------------+----------+--------+-----------+-------+------+------+\n"
     "Nota: per AOM -cpu-used è invertito (8 = più lento/meglio, 0 = più veloce);\n"
     "per NVENC p7 = più lento/meglio, p1 = più veloce. RaV1e/QSV/AMF: più alto = più veloce.",
     "Mapping of the 8 tiers to native flags (from config.rs):\n"
     "+------------+----------+--------+-----------+-------+------+------+\n"
     "| Tier       | SVT-AV1  | RaV1e  | AOM       | NVENC | QSV  | AMF  |\n"
     "|            | -preset  | -speed | -cpu-used |       |      |      |\n"
     "+------------+----------+--------+-----------+-------+------+------+\n"
     "| Slow       | 0        | 0      | 8         | p7    | p1   | 0    |\n"
     "| Quality    | 2        | 1      | 6         | p6    | p2   | 17   |\n"
     "| Balanced   | 4        | 2      | 5         | p5    | p3   | 33   |\n"
     "| Balanced+  | 5        | 3      | 4         | p4    | p4   | 42   |\n"
     "| Medium     | 6        | 4      | 4         | p4    | p4   | 50   |\n"
     "| Fast       | 8        | 6      | 3         | p3    | p5   | 67   |\n"
     "| Very Fast  | 10       | 8      | 2         | p2    | p6   | 83   |\n"
     "| Ultra Fast | 12       | 10     | 0         | p1    | p7   | 100  |\n"
     "+------------+----------+--------+-----------+-------+------+------+\n"
     "Note: AOM -cpu-used is inverted (8 = slowest/best, 0 = fastest); NVENC\n"
     "p7 = slowest/best, p1 = fastest. RaV1e/QSV/AMF: higher = faster."),
    ("opt",
     "GLOBAL ENGINE — Workers\nNumero di worker paralleli (Auto, 1, 2, 3, 4, 6 o 8). Auto sceglie il numero ottimale in base ai thread CPU e alla risoluzione del video. Più worker aumentano il throughput sulla CPU. Non c'e un limite automatico di memoria: su una VM da 8 GB la validazione ha retto senza cap (swap sotto 2 GiB su episodi e film); su macchine piu piccole il numero di worker resta una scelta esplicita (campo workers o --workers).",
     "GLOBAL ENGINE — Workers\nNumber of parallel workers (Auto, 1, 2, 3, 4, 6 or 8). Auto selects the optimal count based on CPU threads and video resolution. More workers increase CPU throughput. There is no automatic memory cap: validation on an 8 GB VM held without one (swap under 2 GiB on episodes and a film); on smaller machines the worker count stays an explicit choice (workers field or --workers)."),
     ("opt",
      "FILE DEFAULTS — 3D Mode\nModalità stereoscopica: Auto (default) rileva automaticamente il packing Side-by-Side / Top-and-Bottom dai tag del contenitore, dai side-data di frame-packing H.264/HEVC o dai token del nome file (hsbs, sbs, full-sbs, htab, tab, hou, ou, 3d.sbs, 3d.tab); Off forza il 2D; SBS e TAB impongono il packing. La differenza Half/Full è classificata dalla risoluzione e dal SAR in modo che il rapporto d'immagine (DAR) resti corretto. Il metadata stereo_mode (elemento nativo StereoMode su MKV/WebM, forma descrittiva su MP4/M4V) e il flag -aspect vengono propagati nel remux: i TV 3D e i player VR (Bigscreen, Skybox, Kodi, VLC) passano automaticamente in modalità 3D.",
      "FILE DEFAULTS — 3D Mode\nStereoscopy mode: Auto (default) detects Side-by-Side / Top-and-Bottom packing from container tags, H.264/HEVC frame-packing side data or filename tokens (hsbs, sbs, full-sbs, htab, tab, hou, ou, 3d.sbs, 3d.tab); Off forces 2D; SBS and TAB force the packing. Half vs Full is classified from the resolution and the SAR so the display aspect ratio (DAR) stays correct. The stereo_mode metadata (native StereoMode element on MKV/WebM, descriptive form on MP4/M4V) and the -aspect flag are propagated into the remux: 3D TVs and VR players (Bigscreen, Skybox, Kodi, VLC) switch to 3D mode automatically."),
    ("opt",
      "FILE DEFAULTS — Tracks\nSelezione delle tracce da preservare nell'output. Con una sola sorgente (codifica di un singolo file) il menu elenca le tracce reali del file: una checkbox per ogni traccia audio/sottotitolo etichettata come \"#<index> [<lingua>] <codec> <canali> — <titolo>\" (ad es. \"#1 [ita] dts 6ch — Italiano\"), più i file esterni rilevati accanto alla sorgente (.srt e file audio), i flag Chapters e Attachments (font e cover art incorporati negli MKV) e il pulsante Reset to defaults. Con più file in coda il menu mostra invece il filtro per lingua: \"Keep all tracks\" oppure una checkbox per ogni lingua scoperta (le lingue vengono rilevate dalle sorgenti e dagli item già profilati); deselezionare una lingua esce automaticamente da \"Keep all tracks\" mantenendo tutte le altre attive, e riattivarlo le riabilita tutte. Il filtro globale è persistito in settings.json (track_filter), le selezioni per-item in queue_state.json (sezione 4).",
      "FILE DEFAULTS — Tracks\nSelection of the streams to preserve in the output. With a single source (encoding a single file) the menu lists the file's real tracks: one checkbox per audio/subtitle stream labelled like \"#<index> [<lang>] <codec> <channels> — <title>\" (e.g. \"#1 [ita] dts 6ch — Italiano\"), plus the external files discovered next to the source (.srt and audio files), the Chapters and Attachments flags (fonts and cover art embedded in MKVs) and a Reset to defaults button. With several files queued the menu instead shows the language filter: \"Keep all tracks\" or one checkbox per discovered language (languages are discovered from the sources and from already-probed items); unchecking a language automatically drops out of \"Keep all tracks\" keeping all the others checked, and re-checking it re-enables everything. The global filter persists in settings.json (track_filter); per-item selections live in queue_state.json (section 4)."),
    ("opt",
     "FILE DEFAULTS — Film grain\nOff: nessuno; Auto (ISO): stimato per scena dall'analisi del rumore; Fixed: livello fisso (1-35) selezionabile con lo slider Grain level. Vedi sezione 6 per i dettagli della calibrazione.",
     "FILE DEFAULTS — Film grain\nOff: none; Auto (ISO): estimated per scene from noise analysis; Fixed: fixed level (1-35), selectable via the Grain level slider. See section 6 for calibration details."),
    ("opt",
     "GLOBAL ENGINE — 10-bit\nAbilita la codifica 10-bit (yuv420p10le, 1024 livelli per canale) invece dell'8-bit (yuv420p, 256 livelli per canale) — 4x più gradazioni, che riducono il banding nei cieli e sulle pelli ed è richiesto per l'HDR. Default: abilitato.",
     "GLOBAL ENGINE — 10-bit\nEnables 10-bit encoding (yuv420p10le, 1024 levels per channel) instead of 8-bit (yuv420p, 256 levels per channel) — 4x more gradations, which reduces gradient banding in skies and skin tones and is required for HDR. Default: enabled."),
    ("opt",
     "GLOBAL ENGINE — Metric\nMetrica di qualità percepita usata per la verifica: VMAF (predefinita), XPSNR o SSIM. Rilevata automaticamente all'avvio se disponibile. Tutti i punteggi sono su scala 0-100 (più alto = migliore).",
     "GLOBAL ENGINE — Metric\nPerceptual quality metric used for verification: VMAF (default), XPSNR or SSIM. Auto-detected at startup when available. All scores are on a 0-100 scale (higher = better)."),
    ("opt",
     "FILE DEFAULTS — Target quality\nQualità target su scala 70.0-99.0. Valori più alti = maggiore qualità (e bitrate). La qualità target viene mappata in un CRF iniziale (vedi sezione 5).",
     "FILE DEFAULTS — Target quality\nTarget quality on the 70.0-99.0 scale. Higher values = higher quality (and bitrate). The target maps to an initial CRF (see section 5)."),
    ("opt",
     "FILE DEFAULTS — Min bitrate\nFloor del bitrate minimo come percentuale del bitrate medio della sorgente (min_bitrate_fraction = floor_pct / 100). Impedisce di comprimere eccessivamente contenuti semplici: l'output non scende sotto la frazione impostata. Attivato col checkbox 'Min bitrate'; il cursore percentuale (10-100%) è abilitato solo quando il checkbox è attivo. Default: disabilitato. Consigliato in particolare per sorgenti a bassa risoluzione/qualità, dove VMAF non è affidabile (vedi la sezione sulla verifica della qualità).",
     "FILE DEFAULTS — Min bitrate\nMinimum-bitrate floor as a percentage of the source average bitrate (min_bitrate_fraction = floor_pct / 100). It prevents over-compressing simple content so the output never drops below that fraction. Enabled via the 'Min bitrate' checkbox; the percentage slider (10-100%) is only enabled while the checkbox is checked. Default: disabled. Especially recommended for low-resolution/low-quality sources, where VMAF is not reliable (see the quality-verification section)."),
    ("opt",
     "Save log\nSalva il log completo dell'operazione in un file <output>.log accanto all'output generato.",
     "Save log\nWrites the full job log to an <output>.log file next to the generated output."),
    ("opt",
     "Hide FFmpeg cmds\nFiltra le righe dei comandi ffmpeg/ffprobe dalla vista della console, mostrando solo i messaggi di log. Default: attivo.",
     "Hide FFmpeg cmds\nFilters raw ffmpeg/ffprobe command lines off the console view, showing only the log messages. Default: on."),
     ("opt",
      "Hide procs\nFiltra anche le righe di ciclo di vita dei processi ([PROC] pid=… start/done/killed), che riportano lo scopo di ogni processo avviato (sondaggio, codifica, misura VMAF, remux…). Utile per una console più pulita durante job lunghi; la scelta è persistita in settings.json. Default: disattivo.",
      "Hide procs\nAlso filters the process lifecycle lines ([PROC] pid=… start/done/killed), which report the purpose of every spawned process (probing, encoding, VMAF measurement, remux…). Useful for a cleaner console during long jobs; the choice persists in settings.json. Default: off."),
     ("opt",
      "Timestamps\nAntepone a ogni riga della console il proprio orario locale (HH:MM:SS.mmm): la durata di fasi e comandi si misura leggendo due righe consecutive. Default: attivo; la scelta è persistita in settings.json.",
      "Timestamps\nPrefixes every console line with its own local wall-clock time (HH:MM:SS.mmm), so the duration of phases and commands can be measured by reading two consecutive lines. Default: on; the choice persists in settings.json."),
    ("opt",
     "Theme\nCambia il tema dell'applicazione dal toolbar della console. 'Auto' segue la preferenza di colore del sistema operativo; 'Dark' e 'Light' forzano rispettivamente il tema scuro o chiaro. Il pulsante cicla Auto -> Dark -> Light -> Auto.",
     "Theme\nChanges the application theme from the console toolbar. 'Auto' follows the operating system's color preference; 'Dark' and 'Light' force the dark or light theme respectively. The button cycles Auto -> Dark -> Light -> Auto."),
    ("opt",
     "Barra di avanzamento e stime\nSotto la card Coda una sola barra di avanzamento mostra la percentuale del chunk corrente con il testo di stato sovrapposto al centro: progresso del file, chunk completati, tempo trascorso, File ETA e Queue ETA. Con più file in coda le stime sono per-file e per-coda; oltre le 24 ore la durata è formattata in giorni (es. 47d 23:43:39).",
     "Progress bar and estimates\nBelow the Queue card a single progress bar shows the current chunk percentage with the status text overlaid at the centre: file progress, completed chunks, elapsed time, File ETA and Queue ETA. With multiple files queued, estimates are reported per file and per queue; durations past 24 hours are formatted in days (e.g. 47d 23:43:39)."),
     ("p",
      "Barra inferiore: Start / Resume Queue, Stop e Cancel\nQuando in coda esiste uno stato recuperabile il pulsante Start cambia etichetta in \"Resume Queue\" (il tooltip indica quanti chunk il resume salterà). Mentre la coda gira il pulsante di sinistra è \"Stop\" (grigio): mette in pausa senza perdere nulla — chunk completati, state e clip di riferimento restano sul disco e il riparto riprende da lì. Il pulsante rosso di destra è \"Cancel\": arresto distruttivo, che scarta anche il clip di riferimento del chunk in corso (quelli già completati restano riutilizzabili). \"Open Output Folder\" è stato rimosso: la cartella si apre dal percorso in toolbar.",
      "Bottom bar: Start / Resume Queue, Stop and Cancel\nWhen a resumable state exists in the queue the Start button relabels to \"Resume Queue\" (its tooltip states how many chunks the resume will skip). While the queue runs the left button is \"Stop\" (grey): it pauses without losing anything — completed chunks, state and reference clips stay on disk and a restart resumes from there. The red button on the right is \"Cancel\": a destructive stop that also discards the in-flight chunk's reference clip (completed ones stay reusable). \"Open Output Folder\" was removed: the folder is opened from the toolbar path."),

    ("h", "Codificatori disponibili", "Available encoders"),
     ("opt",
      "Rilevamento disponibilità\nOgni encoder viene verificato con un encode di test di un fotogramma verso un sink nullo (timeout 3 s): ffmpeg -encoders elenca tutti i wrapper compilati nel build anche senza GPU/driver corrispondente, quindi è considerato disponibile solo chi supera il test. Le voci che falliscono appaiono grigie con la nota \"not detected\" nel menu Encoder; se l'encoder selezionato non è disponibile, un avviso indica il fallback che il job userà automaticamente (SVT-AV1 se presente), così la scelta non fallisce in silenzio a runtime.",
      "Availability detection\nEvery encoder is verified with a 1-frame null-sink test encode (3 s timeout): ffmpeg -encoders lists every wrapper compiled into the build even without the matching GPU/driver, so only encoders that pass the probe count as available. Entries that fail appear greyed out with the \"not detected\" note in the Encoder menu; when the selected encoder is unavailable, a warning names the fallback the job will use automatically (SVT-AV1 when present), so the choice never fails silently at runtime."),
    ("opt", "SVT-AV1 (SW)\nCodificatore software AV1 di riferimento; migliore qualità per bit. Supporta la sintesi della grana pellicola.",
     "SVT-AV1 (SW)\nReference-quality software AV1 encoder; best quality per bit. Supports film-grain synthesis."),
    ("opt", "RaV1e (SW)\nCodificatore software AV1 basato su Rust; veloce e buona qualità.",
     "RaV1e (SW)\nRust-based software AV1 encoder; fast, good quality."),
    ("opt", "AOM AV1 (SW)\nCodificatore di riferimento AOM ufficiale; qualità molto alta ma lento.",
     "AOM AV1 (SW)\nOfficial AOM reference encoder; very high quality but slow."),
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
     "Analisi\nIl sorgente viene analizzato; le scene vengono rilevate dal segnale di scena (scdet) e la complessità per scena calcolata per assegnare un CRF iniziale. Se il rilevamento non trova alcun taglio, viene usato un fallback a chunk a intervallo fisso.",
     "Analysis\nThe source is analyzed; scenes are detected from the scene-change signal (scdet) and per-scene complexity is computed to assign an initial CRF. If no cuts are detected, a fixed-interval chunking fallback is used."),
    ("opt",
     "Codifica per-scena\nOgni scena viene codificata in modo indipendente come chunk e verificata contro la qualità target. Se non raggiunta, i retry abbassano il CRF (più dati) in modo adattivo: il passo è 2, 4, 6 o 8 punti CRF in base alla distanza dal target, oppure 4 punti quando la verifica fallisce. Massimo 12 retry (13 tentativi totali) o fino al floor di CRF 14; il tentativo migliore (punteggio più alto) viene conservato.",
     "Per-scene encoding\nEach scene is encoded independently as a chunk and verified against the target quality. If not met, retries lower the CRF (more data) adaptively: the step is 2, 4, 6 or 8 CRF points depending on how far the result is from the target, or 4 points when verification fails. Up to 12 retries (13 attempts total) or until the CRF 14 floor; the best attempt (highest score) is kept."),
    ("opt",
     "Giunzione e remux\nI segmenti vengono uniti in un unico file, poi remuxati nel contenitore selezionato (mp4/mkv/webm/m4v). I sottotitoli preservano il container originale quando possibile, con fallback graduale (video+audio+sottotitoli -> video+audio -> video-only). Anche le tracce audio esterne situate accanto al sorgente vengono montate nel remux finale subito dopo quelle integrate (vedi la voce successiva). I metadati HDR (MaxCLL/MaxFALL, mastering display, content light level) vengono rilevati dalla sorgente e propagati all'encoder e al remux. Solo le tracce selezionate nel menu Tracks vengono incluse nel remux (di default tutte).",
     "Join & remux\nSegments are joined into a single file, then remuxed into the selected container (mp4/mkv/webm/m4v). Subtitles preserve the original container when possible, with gradual fallback (video+audio+subtitle -> video+audio -> video-only). External audio tracks found next to the source are muxed into the final remux right after the embedded ones (see the next entry). HDR metadata (MaxCLL/MaxFALL, mastering display, content light level) is probed from the source and propagated to the encoder and the remux. Only the streams selected in the Tracks menu are included in the remux (all by default)."),
     ("opt",
      "Controllo dello spazio su disco\nPrima del job viene stimato lo spazio necessario (2× la dimensione della sorgente più 256 MB di margine, perché il work dir tiene a regime chunk, video combinato e output) e confrontato con lo spazio libero del filesystem di output: se è insufficiente il job si blocca subito con un errore [DISK] chiaro invece di morire a metà. Durante la codifica il loop dei chunk viene messo in pausa prima di ogni nuovo chunk se lo spazio scende sotto 1 GB liberi o il 5% della capacità, con avvisi [DISK] nel log e ripresa automatica quando lo spazio viene liberato.",
      "Disk space check\nBefore the job the required space is estimated (2x the source size plus 256 MB of headroom, because the work dir keeps chunks, the combined video and the output at peak) and compared against the free space on the output filesystem: when insufficient the job fails immediately with a clear [DISK] error instead of dying half-way. During encoding the chunk loop pauses before each new chunk while free space drops below 1 GB or 5% of capacity, with [DISK] log warnings and automatic resumption once space is freed."),
    ("opt",
     "Sottotitoli .srt esterni\nI file .srt situati accanto al sorgente vengono rilevati automaticamente e inclusi nel remux finale. Vengono riconosciuti i file con lo stesso nome del sorgente (Movie.srt) o con suffissi di lingua/tag (Movie.it.srt, Movie.eng.srt, Movie.it.forced.srt, Movie.en.sdh.srt), indipendentemente dal maiuscolo/minuscolo. Dai suffissi viene estratta la lingua (codici a 2 lettere mappati in ISO-639-2: it→ita, en→eng, es→spa, fr→fre, de→ger, pt→por, ja→jpn, ko→kor, zh→chi, ru→rus, nl→dut, pl→pol; sconosciute → und), un titolo leggibile (es. \"Italiano\", \"English (SDH)\", \"Italiano (Forced)\") e la disposition forced quando presente nel nome. Il codec segue il contenitore: MKV conserva gli SRT come sottotitoli srt con metadati completi; MP4/M4V li converte in mov_text per la compatibilità con i player; WebM li converte in WebVTT (il muxer Matroska supporta il codec webvtt). Un .srt malformato non fa fallire la job: il remux degrada gradualmente come descritto sopra. I file rilevati vengono elencati nel log e nella sezione \"External Subtitles\" del rapporto. Sono elencati anche in anteprima nella card sorgente prima del lancio.",
     "External .srt subtitles\n.srt files located next to the source are discovered automatically and included in the final remux. Files named like the source (Movie.srt) or with language/tag suffixes (Movie.it.srt, Movie.eng.srt, Movie.it.forced.srt, Movie.en.sdh.srt) are recognized, case-insensitively. The suffixes are parsed into a language code (2-letter codes mapped to ISO-639-2: it→ita, en→eng, es→spa, fr→fre, de→ger, pt→por, ja→jpn, ko→kor, zh→chi, ru→rus, nl→dut, pl→pol; unknown → und), a readable title (e.g. \"Italiano\", \"English (SDH)\", \"Italiano (Forced)\"), and the forced disposition when present in the name. The codec follows the container: MKV keeps them as srt subtitles with full metadata; MP4/M4V convert them to mov_text for player compatibility; WebM converts them to WebVTT (the Matroska-based muxer supports the webvtt codec). A malformed .srt never fails the job: the remux degrades gradually as described above. Discovered files are logged and listed in the \"External Subtitles\" section of the report. They are also previewed on the source card before launching."),
     ("opt",
      "Tracce audio esterne\nAnche i file audio situati accanto al sorgente vengono rilevati automaticamente e inclusi nel remux finale, come i sottotitoli .srt. Estensioni riconosciute: mka, ac3, eac3, dts, dtshd, aac, m4a, opus, ogg, flac, mp3, wav; corrispondenza per nome esatto (Movie.mka) o con suffissi di lingua/tag (Movie.it.mka, Movie.ita.ac3, Movie.en.dts, Movie.it.commentary.aac), indipendentemente dal maiuscolo/minuscolo e ordinata per nome. Dai suffissi viene estratta la lingua (stessa mappa ISO-639-2 dei sottotitoli; sconosciute → und) e un titolo leggibile (es. \"Italiano\", \"English\", \"Italiano (Commentary)\"), applicato come metadato title del flusso. La gestione segue l'impostazione Audio e il contenitore: in Copy i codec compatibili (aac, ac3, eac3, flac, opus, mp3) vengono copiati in MKV; per MP4/M4V i codec che MP4 non può contenere (dts, dtshd, PCM grezzo, ...) vengono ricodificati in AAC; per WebM tutte le tracce esterne vengono ricodificate in libopus 128k. In Opus 128k/96k anche le tracce esterne vengono ricodificate in libopus al bitrate scelto. Un file audio malformato non fa fallire la job: il remux degrada gradualmente come descritto sopra. I file rilevati vengono elencati nel log e nella sezione \"External Audio\" del rapporto; sono elencati anche in anteprima nella card sorgente prima del lancio.",
      "External audio tracks\nAudio files located next to the source are also discovered automatically and included in the final remux, like the .srt subtitles. Recognised extensions: mka, ac3, eac3, dts, dtshd, aac, m4a, opus, ogg, flac, mp3, wav; matching by exact name (Movie.mka) or with language/tag suffixes (Movie.it.mka, Movie.ita.ac3, Movie.en.dts, Movie.it.commentary.aac), case-insensitively and sorted by name. The suffixes are parsed into a language code (the same ISO-639-2 mapping as the subtitles; unknown → und) and a readable title (e.g. \"Italiano\", \"English\", \"Italiano (Commentary)\"), applied as the stream's title metadata. Handling follows the Audio setting and the container: in Copy, compatible codecs (aac, ac3, eac3, flac, opus, mp3) are copied into MKV; for MP4/M4V the codecs MP4 cannot store (dts, dtshd, raw PCM, ...) are transcoded to AAC; for WebM every external track is transcoded to libopus 128k. With Opus 128k/96k the external tracks are re-encoded to libopus at the chosen bitrate too. A malformed audio file never fails the job: the remux degrades gradually as described above. Discovered files are logged and listed in the \"External Audio\" section of the report. They are also previewed on the source card before launching."),
     ("opt",
      "3D SBS/TAB\nLa geometria del frame 3D packed attraversa invariata l'intera pipeline (rilevamento scene, estrazione chunk, codifica e verifica VMAF/XPSNR/SSIM): nessun filtro di scala tocca i frame, quindi riferimento e chunk codificato mantengono la geometria identica e il SAR/DAR viene preservato. In fase di remux il tag stereo_mode viene propagato nell'output (MKV/WebM: elemento StereoMode 1 per SBS, 3 per TAB; MP4/M4V/MOV: side_by_side_left / top_bottom_left) e -aspect viene ripetuto quando il SAR della sorgente non è quadrato, così i TV 3D e i player VR riconoscono il file come 3D. Il risultato è registrato nel log come riga [3D] e nella riga \"3D Stereo Mode\" del rapporto.",
      "3D SBS/TAB\nThe packed 3D frame geometry passes through the whole pipeline unchanged (scene detection, chunk extraction, encoding and VMAF/XPSNR/SSIM verification): no scale filter touches the frames, so reference and encoded chunks keep identical geometry and the SAR/DAR is preserved. At remux time the stereo_mode tag is propagated into the output (MKV/WebM: StereoMode element 1 for SBS, 3 for TAB; MP4/M4V/MOV: side_by_side_left / top_bottom_left) and -aspect is re-stated whenever the source SAR is non-square, so 3D TVs and VR players recognise the file as 3D. The outcome is logged as a [3D] line and recorded in the report's \"3D Stereo Mode\" line."),
    ("h", "Blu-ray folder (BDMV)", "Blu-ray folder (BDMV)"),
    ("p",
     "Una cartella Blu-ray è un rip completo di disco: una directory che contiene BDMV/index.bdmv più la struttura BDMV/PLAYLIST (*.mpls), BDMV/CLIPINF (*.clpi) e BDMV/STREAM (*.m2ts / *.ssif). ChunkEncoder accetta una cartella Blu-ray come sorgente completa sia dalla GUI (pulsante BD Folder..., trascinamento sulla finestra, Aggiungi cartella..., scansione ricorsiva) sia dalla CLI (input -i o argomento posizionale). La cartella viene riconosciuta dalla presenza di BDMV/index.bdmv (anche selezionando direttamente la sottocartella BDMV). Il film viene estratto una volta sola in un MKV di lavoro accanto all'output (-playlist <N> -i \"bluray:<radice>\" -map 0 -c copy tramite il protocollo libbluray dell'ffmpeg incluso) e la pipeline closed-loop normale — analisi delle scene, chunk, verifica VMAF/XPSNR/SSIM, remux — codifica da quel file senza alcuna modifica. Il file di lavoro viene eliminato al termine con successo.",
     "A Blu-ray folder is a full disc rip: a directory containing BDMV/index.bdmv plus the BDMV/PLAYLIST (*.mpls), BDMV/CLIPINF (*.clpi) and BDMV/STREAM (*.m2ts / *.ssif) structure. ChunkEncoder accepts a Blu-ray folder as a complete source both from the GUI (BD Folder... button, drag-and-drop onto the window, Add Folder..., recursive scans) and from the CLI (-i input or positional argument). The folder is recognized by the presence of BDMV/index.bdmv (also when the BDMV subfolder itself is selected). The movie is extracted once into a working MKV next to the output (-playlist <N> -i \"bluray:<root>\" -map 0 -c copy via the bundled ffmpeg's libbluray protocol) and the normal closed-loop pipeline — scene analysis, chunks, VMAF/XPSNR/SSIM verification, remux — encodes from that file unchanged. The working file is removed on successful completion."),
    ("opt",
     "Selezione della playlist\nLe playlist vengono enumerate leggendo direttamente i file BDMV/PLAYLIST/*.mpls (parser compatibile con libbluray: span In/Out dei PlayItem in tick da 45 kHz). Di default viene selezionata automaticamente la playlist più ricca di tracce (più tracce audio e sottotitoli) tra i candidati lunghi (almeno 10 minuti) — è il film principale, perché un loop di sfondo può durare anche più del film ma ha poche tracce; la tabella completa (numero + durata) è registrata nel log come righe [BD]. Dalla GUI il selettore \"BD playlist\" (accanto al campo sorgente, visibile quando la sorgente è una cartella Blu-ray) elenca tutte le playlist — i candidati probabili in cima, contrassegnati e annotati con il numero di tracce audio/sottotitoli — e permette di fissarne una; dalla CLI si usa --bd-playlist <N> (oppure 'auto' per il default). Le lingue delle tracce audio e sottotitolo sono lette dalle tabelle CLIPINF del disco (BDMV/CLIPINF/*.clpi, associate per stream-id) e scritte nell'MKV in uscita, così il player le etichetta correttamente e il filtro per lingua funziona anche sui Blu-ray. Le playlist più corte di 180 secondi (bonus, trailer) vengono estratte direttamente dai loro file clip .m2ts (fallback quando il protocollo bluray: le esclude), quindi ogni playlist del disco è codificabile.",
     "Playlist selection\nPlaylists are enumerated by parsing the BDMV/PLAYLIST/*.mpls files directly (libbluray-compatible parser: PlayItem In/Out spans in 45 kHz ticks). By default the playlist with the richest track list (the most audio and subtitle tracks) among the long candidates (at least 10 minutes) is chosen — the main movie, because a background loop can run longer than the film yet carry few tracks; the full table (number + duration) is logged as [BD] lines. In the GUI the \"BD playlist\" selector (next to the source field, visible when the source is a Blu-ray folder) lists every playlist — likely candidates on top, starred and annotated with their audio/subtitle track counts — and lets you pin one; from the CLI use --bd-playlist <N> (or 'auto' for the default). Audio and subtitle track languages are read from the disc's CLIPINF tables (BDMV/CLIPINF/*.clpi, matched per stream id) and written into the output MKV, so players label them correctly and the language filter works on Blu-ray discs too. Playlists shorter than 180 seconds (bonus features, trailers) are extracted directly from their .m2ts clip files (fallback used when the bluray: protocol excludes them), so every playlist on the disc is encodable."),
    ("opt",
     "Blu-ray 3D (MVC)\nUn disco 3D che contiene flussi dipendenti SSIF (BDMV/STREAM/*.ssif) viene rilevato come 3D e instradato attraverso la pipeline MVC esistente (decoder in vendor/ → impilamento Full-SBS / Full-TAB), esattamente come i rip MakeMKV. Con 3D Mode diverso da Off la sola presenza degli SSIF forza il percorso MVC (libbluray potrebbe esporre solo la vista base, in tal caso lo stacker ripiega sulla duplicazione della vista decodificata con una nota nel log). La modalità 2D/3D rilevata è riportata da --dry-run.",
     "3D Blu-ray (MVC)\nA 3D disc carrying SSIF dependent-view streams (BDMV/STREAM/*.ssif) is detected as 3D and routed through the existing MVC pipeline (vendor/ decoder → Full-SBS / Full-TAB stacking), exactly like MakeMKV rips. With 3D Mode other than Off the SSIF presence alone forces the MVC path (libbluray may expose only the base view, in which case the stacker falls back to duplicating the decoded view with a log note). The detected 2D/3D mode is reported by --dry-run."),
    ("opt",
     "Capitoli, audio e tracce esterne\nI marcatori capitolo della playlist (PlayListMark) vengono portati nell'output tramite un file ffmetadata mappato al remux, quindi i marker del disco sopravvivono nella codifica. Tutti i flussi audio/sottotitolo della playlist sono preservati dal remux del file di lavoro. I sottotitoli .srt e le tracce audio esterni vengono cercati dentro la cartella radice o accanto ad essa, abbinati al nome della radice (Movie_Name.it.srt, Movie_Name.eng.ac3); l'output auto-nominato usa il nome della cartella radice (Movie_Name/ → Movie_Name.av1.mkv).",
     "Chapters, audio and external tracks\nThe playlist's chapter markers (PlayListMark) are carried into the output through an ffmetadata file mapped at remux time, so the disc's markers survive the encode. Every audio/subtitle stream of the playlist is preserved by the working-file remux. External .srt subtitles and audio tracks are searched inside the root folder or beside it, matched against the root's name (Movie_Name.it.srt, Movie_Name.eng.ac3); the auto-named output uses the root folder's name (Movie_Name/ → Movie_Name.av1.mkv)."),
     ("opt",
      "Blu-ray 3D (MVC)\nI sorgenti H.264 MVC (multiview: rips MakeMKV/BD 3D) vengono rilevate in fase di probe dal profile Stereo High / Multiview High, da views >= 2, dal tag stereo_mode o dall'estensione .ssif. Con 3D Mode Auto o SBS le due viste vengono decodificate con il decoder incluso in vendor/ (ordine di priorita: FRIMDecode64/FRIMDecode, poi sample_decode, poi ldecod) e impilate in Full-SBS (3840x1080 per il 1080p, SAR 1:2); con TAB in Full-TAB (1920x2160, SAR 2:1), cosi il DAR 16:9 resta esatto. Il file impilato attraversa la pipeline closed-loop normale (scene, codifica, verifica VMAF/XPSNR/SSIM) e il remux propagano stereo_mode e il DAR nel contenitore finale. Con 3D Mode Off la vista dipendente viene saltata e viene codificata la base view 2D. Se nessun decoder e presente in vendor/ o bin/ compare un errore con la lista dei binari attesi; per rigenerarli: vendor/build_mvc_decoder.sh (WSL Debian + mingw-w64). Dettagli in vendor/README.md.",
      "Blu-ray 3D (MVC)\nH.264 MVC (multiview) sources (MakeMKV/BD 3D rips) are detected at probe time from the Stereo High / Multiview High profile, views >= 2, the stereo_mode tag or the .ssif extension. With 3D Mode Auto or SBS the two views are decoded with the decoder bundled in vendor/ (priority: FRIMDecode64/FRIMDecode, then sample_decode, then ldecod) and stacked into Full-SBS (3840x1080 for 1080p, SAR 1:2); with TAB into Full-TAB (1920x2160, SAR 2:1), keeping the 16:9 DAR exact. The stacked file goes through the normal closed-loop pipeline (scenes, encoding, VMAF/XPSNR/SSIM verification) and the remux propagates stereo_mode and the DAR into the final container. With 3D Mode Off the dependent view is skipped and the 2D base view is encoded. When no decoder is present in vendor/ or bin/ an error lists the expected binaries; regenerate them with vendor/build_mvc_decoder.sh (WSL Debian + mingw-w64). Details in vendor/README.md."),
    ("opt",
     "Rapporto\nViene generato un file testo del rapporto (<name>_report.txt) accanto all'output. Include: codec, risoluzione, fps, bitrate, codificatore, passaggi e qualità misurata (con il modello VMAF usato e il controllo finale sull'intero file); il timestamp in UTC; i sottotitoli .srt esterni e le tracce audio esterne rilevati accanto al sorgente (sezioni \"External Subtitles\" e \"External Audio\"); le impostazioni effettivamente applicate alla job (ten-bit, worker, frazione di bitrate minimo, modalità di grain, codec audio, modalità 3D, durata di esecuzione, cumulativa attraverso i resume); le dimensioni di input/output e il rapporto di compressione; la distribuzione del bitrate di output per chunk; il ledger dei probe verso l'alto (\"Upward probes: X run, Y promoted\"); il ledger dei tentativi marginali scartati (\"Best earlier attempt kept: N chunks, X.X MB saved\"); e le statistiche per chunk su CRF usato, retry e grana pellicola.",
     "Report\nA text report (<name>_report.txt) is generated next to the output. It includes: codec, resolution, fps, bitrate, encoder, passes, and measured quality (with the VMAF model used and the final whole-file check); the UTC timestamp; the external .srt subtitles and audio tracks discovered next to the source (\"External Subtitles\" and \"External Audio\" sections); the settings actually applied to the job (ten-bit, workers, min-bitrate fraction, film-grain mode, audio codec, 3D stereo mode, elapsed time cumulative across resumes); the input/output sizes and compression ratio; the per-chunk output-bitrate distribution; the upward-probe ledger (\"Upward probes: X run, Y promoted\"); the marginal-attempt ledger (\"Best earlier attempt kept: N chunks, X.X MB saved\"); and per-chunk statistics on the CRF used, retries, and film grain."),
     ("p",
      "Il controllo whole-file finale (riga \"Final whole-file check\" nel report) rimesura l'output giunto contro il sorgente con lo stesso modello dei chunk: è una rete di sicurezza per artefatti di giunzione/remux, non il gate di qualità — il gate di qualità è il ledger per-chunk (media e p5 per scena). Il valore whole-file può però leggere più basso dei punteggi per-chunk su contenuti scuri o rumorosi, ed è un comportamento atteso, non una corruzione: i modelli VMAF (anche v1.0.16 3d0h) crollano su singoli frame quasi neri dove la grana sintetica differisce da quella reale del sorgente; questi frame isolati (punteggi 0-20) dominano il p5 calcolato su tutti i frame e abbassano la media, mentre il ledger per-chunk li tollera già perché la soglia adattiva sul p5 e l'accettazione best-effort li gestiscono scena per scena.",
      "The final whole-file check (the \"Final whole-file check\" line in the report) re-measures the joined output against the source with the same model used for the chunks: it is a safety net for join/remux artifacts, not the quality gate — the quality gate is the per-chunk ledger (mean and p5 per scene). The whole-file value can still read lower than the per-chunk scores on dark or noisy content, and that is expected behaviour, not corruption: the VMAF models (even v1.0.16 3d0h) collapse on isolated near-black frames where the synthesized grain differs from the source's real grain; those isolated frames (scores 0-20) dominate the p5 computed over all frames and drag the mean down, while the per-chunk ledger already tolerates them because the adaptive p5 threshold and the best-effort acceptance handle them scene by scene."),
     ("p",
      "Per rendere leggibile questa differenza il report riporta la distribuzione dei frame drop: \"Low-score frames (<50): X% over N runs; worst run A-B s\" indica quanti sono e dove sono concentrati i frame sotto 50 (tipicamente scene scure). Quando il p5 whole-file è sotto 60 viene eseguito inoltre un controllo denominato \"Grain-matched check\": misura solo le zone di drop (fino a tre finestre non sovrapposte, per un totale di circa sessanta secondi) o, in assenza di drop registrati, una fetta centrale di sessanta secondi, applicando un leggero denoise (hqdn3d) a entrambi i lati; la riga di report riporta anche il punteggio plain sullo stesso insieme di finestre (\"plain same windows\"), così il confronto con il controllo normale è omogeneo: se il denoise alza molto il punteggio, la differenza è grana sintetica contro grana reale, non perdita di qualità. Il controllo whole-file stesso legge i file attraverso il libvmaf integrato nel ffmpeg in dotazione, con lo stesso modello nominato (comprese le varianti 4K e HDR) e senza copie y4m intermedie: nessuna cartella temporanea da decine o centinaia di gigabyte. In pratica: ledger per-chunk = qualità raggiunta; whole-file = sanità del join; un p5 whole-file basso su contenuti scuri con i drop concentrati in scene scure è atteso. Quando il divario è netto il report aggiunge una riga \"Note:\" che riassume questa spiegazione insieme ai due valori di p5.",
      "To make this difference readable the report now includes the drop distribution: \"Low-score frames (<50): X% over N runs; worst run A-B s\" says how many frames score below 50 and where they are concentrated (typically dark scenes). When the whole-file p5 is below 60 a \"Grain-matched check\" also runs: it measures only the drop regions (up to three non-overlapping windows, about sixty seconds in total) or, when no drops were recorded, a centered sixty-second slice, applying a light denoise (hqdn3d) to both sides; the report line also carries the plain score on the same window set (\"plain same windows\"), so the comparison against the normal check is apples-to-apples: if the denoise lifts the score a lot, the gap is synthesized grain versus real grain, not quality loss. The whole-file check itself reads the files through the libvmaf built into the bundled ffmpeg, with the same named model (including the 4K and HDR variants) and no intermediate y4m copies: no tens or hundreds of gigabytes of scratch left behind. In practice: the per-chunk ledger is the achieved quality; the whole-file check is join sanity; a low whole-file p5 on dark content with the drops concentrated in dark scenes is expected. When the gap is stark the report also carries a \"Note:\" line repeating this explanation together with both p5 values."),

    ("h", "4. Coda in batch", "4. Batch queue"),
    ("p",
     "Si possono aggiungere più file/video (file o cartelle, con scansione ricorsiva) alla coda, tramite i pulsanti Add Files…/Add Folder…, il drag & drop sulla finestra, o la riga di comando. I file video riconosciuti sono: mp4, mkv, webm, m4v, mov, avi, ts, mts, wmv, flv. Le cartelle vengono attraversate ricorsivamente e la struttura delle sottocartelle viene preservata nell'output quando è impostata una directory di output di batch (pulsante Output Dir...). Un singolo file aggiunto alla coda finisce direttamente sotto la directory di output di batch, senza sottocartella; la struttura delle sottocartelle viene preservata solo per le aggiunte di cartelle (serie). Le cartelle Blu-ray (struttura BDMV) vengono accodate come un unico titolo Blu-ray — mai come i loro frammenti .m2ts grezzi — e codificate attraverso la pipeline Blu-ray completa (vedi \"Blu-ray folder (BDMV)\"). Il pulsante \"+ Queue\" della toolbar della coda sposta la sorgente caricata (file o cartella Blu-ray) nella coda portando con sé la selezione Tracks e la playlist BD scelta, poi azzera la barra sorgente per il prossimo caricamento.",
     "You can add multiple files/videos (files or folders, with recursive scanning) to the queue via the Add Files…/Add Folder… buttons, drag & drop onto the window, or the command line. Recognized video files are: mp4, mkv, webm, m4v, mov, avi, ts, mts, wmv, flv. Folders are scanned recursively and their subfolder structure is preserved in the output when a batch output directory is set (Output Dir... button). A single file added to the queue lands directly under the batch output directory, without a subfolder; the subfolder structure is preserved only for folder adds (series). Blu-ray folders (BDMV structure) are queued as a single Blu-ray title — never as their raw .m2ts fragments — and encode through the full Blu-ray pipeline (see \"Blu-ray folder (BDMV)\"). The queue toolbar's \"+ Queue\" button moves the loaded source (file or Blu-ray folder) into the queue carrying over the selected Tracks and the chosen BD playlist, then clears the source bar for the next pick."),
    ("opt",
     "Gestione degli elementi\nOgni riga della coda ha un pulsante '×' per rimuoverla (abilitato per gli elementi in attesa). 'Clear Completed' rimuove gli elementi Done/Failed mantenendo Pending/Running; 'Clear All' svuota la coda e azzera la directory di output di batch. 'Stop after current file' mette in pausa la coda al termine del file in elaborazione. La toolbar della coda raggruppa i comandi in quattro famiglie separate da lineette verticali: aggregazione (Add Files…/Add Folder…/+ Queue), destinazione (Output Dir.../×/percorso/Open Dest), opzioni di output (Add .av1 suffix/Stop after current file) e gestione della coda (Clear Completed/Clear All).",
     "Item management\nEvery queue row has an '×' button to remove it (enabled for pending items). 'Clear Completed' removes Done/Failed items while keeping Pending/Running; 'Clear All' empties the queue and resets the batch output directory. 'Stop after current file' pauses the queue once the file being processed completes. The queue toolbar groups its commands into four families divided by thin vertical separators: aggregation (Add Files…/Add Folder…/+ Queue), destination (Output Dir.../×/path/Open Dest), output options (Add .av1 suffix/Stop after current file) and queue management (Clear Completed/Clear All)."),
     ("opt",
      "Target VMAF per item\nOgni riga della coda ha un selettore VMAF compatto: 'Global' usa l'impostazione Target quality, oppure si può fissare un valore dedicato (70-110) solo per quel file — così nello stesso batch si possono codificare film a VMAF 95 ed episodi TV a 90. La scelta è mostrata sulla riga come target effettivo, persiste in queue_state.json e viene usata dal job di quel file (e riportata nel suo <name>_report.txt).",
      "Per-item target VMAF\nEvery queue row carries a compact VMAF selector: 'Global' follows the Target quality setting, or a dedicated value (70-110) can be pinned for that file only — so the same batch can encode movies at VMAF 95 and TV episodes at 90. The choice is shown on the row as the item's effective target, persists in queue_state.json, and is used by that file's job (and reported in its <name>_report.txt)."),
     ("opt",
      "Finestra \"Options…\" per item\nOgni riga Pending della coda ha un pulsante \"Options…\" (\"Options*\" quando l'item ha già override attivi) che apre una finestra persistente con i FILE DEFAULTS sovrascrivibili per quel file: Format, Preset, Film grain, Audio e 3D, seguiti dalla sezione Streams — le tracce reali del file (index, lingua, codec, canali e titolo per ogni traccia, rilevate in background al primo aperto), i file esterni rilevati accanto alla sorgente, i flag Chapters e Attachments e il pulsante Reset to defaults. A differenza di un menu a tendina, la finestra resta aperta mentre si cambiano dropdown e checkbox: si chiude con il pulsante Close, la × della finestra o il tasto Esc. Cambiare Format ricalcola subito l'estensione dell'output; ogni modifica viene persistita in queue_state.json e applicata a quel file quando la coda parte.",
      "Per-item \"Options…\" window\nEvery pending queue row has an \"Options…\" button (\"Options*\" once the item carries overrides) that opens a persistent window with the FILE DEFAULTS overridable for that file: Format, Preset, Film grain, Audio and 3D, followed by the Streams section — the file's real tracks (index, language, codec, channels and title per stream, probed in the background on first open), the external files discovered next to the source, the Chapters and Attachments flags and a Reset to defaults button. Unlike a dropdown menu, the window stays open while you change dropdowns and checkboxes: it closes via the Close button, the window × or the Esc key. Changing Format recomputes the output extension immediately; every change persists in queue_state.json and is applied to that file when the queue runs."),
    ("opt",
     "Salto dei file già codificati\nUn file viene saltato solo quando l'output esiste, supera 10 KB e non sia presente una directory di lavoro .av1_work_<nome>/ accanto ad esso: una directory residua indica che la run precedente è stata annullata o è fallita a metà, quindi il file viene ricodificato. L'esclusione vale anche per i file il cui nome contiene '.av1.' o '_av1.'.",
     "Skipping already-encoded files\nA file is skipped only when its output exists, is larger than 10 KB, and no .av1_work_<name>/ work directory remains next to it: a leftover directory means the previous run was cancelled or failed mid-way, so the file is re-encoded. Files whose name contains '.av1.' or '_av1.' are also excluded from scanning."),
    ("p",
     "Lo stato della coda viene salvato in queue_state.json accanto all'eseguibile e ripristinato al riavvio; gli elementi 'Running' vengono riportati a 'Pending'. Con --resume (CLI) la coda persistente viene ripresa. Al termine di una run completa, non annullata e con almeno un successo, la coda logga e mostra una riga aggregata '[QUEUE DONE] <ok>/<tot> succeeded | <in> -> <out> (<pct>% of source) | Elapsed: <dur>'.",
      "Queue state is saved to queue_state.json next to the executable and restored on restart; 'Running' items return to 'Pending'. With --resume (CLI) the persisted queue is resumed. When a complete, non-cancelled run finishes with at least one success, the queue logs and shows an aggregate line '[QUEUE DONE] <ok>/<tot> succeeded | <in> -> <out> (<pct>% of source) | Elapsed: <dur>'."),
     ("p",
      "Master di cartella e selezione tracce condivisa\nLa checkbox \"Apply to folder\" nella finestra Options rende quell'item il master della sua cartella: i default di codifica si propagano agli elementi Pending della stessa cartella e la selezione tracce pure, ma solo agli item con layout tracce identico (il confronto è per fingerprint; gli altri vengono segnalati come skipped nel log). La selezione fatta in Options viene inoltre ricordata in settings.json insieme al fingerprint del layout su cui è stata fatta: gli elementi aggiunti dopo — anche dopo un riavvio — la ereditano in automatico quando il layout combacia, con la riga '[QUEUE] remembered track selection applied to ...' nel log; un layout diverso non riceve indici sbagliati.",
      "Folder master and shared track selection\nThe \"Apply to folder\" checkbox in the Options window makes that item the master of its folder: the encoding defaults propagate to the Pending items of the same folder, and so does the track selection — but only to items with an identical track layout (the comparison is by fingerprint; the others are reported as skipped in the log). The selection made in Options is also remembered in settings.json together with the fingerprint of the layout it was made on: items added afterwards — even after a restart — inherit it automatically when the layout matches, logged as '[QUEUE] remembered track selection applied to ...'; a different layout never receives wrong indices."),
     ("p",
      "Resume non distruttivo dell'analisi\nLo state di un job (state.json) memorizza size e mtime della sorgente e il piano delle scene: quando una ripartenza trova lo stesso sorgente (stesso size+mtime) e un piano salvato, il frame probe e il scene detection vengono saltati ('[RESUME] scene plan recovered from state.json') e i chunk già verificati restano validi; una modifica alla sorgente a parità di size invalida il cache. Gli state più vecchi, privi di mtime, vengono comunque tollerati.",
      "Non-destructive analysis resume\nA job's state (state.json) records the source size and mtime plus the scene plan: when a restart finds the same source (same size+mtime) and a stored plan, the frame probe and scene detection are skipped ('[RESUME] scene plan recovered from state.json') and the already-verified chunks stay valid; a same-size source edit invalidates the cache. Older states without mtime are still tolerated."),
    ("h", "5. Controllo della qualità", "5. Quality control"),
    ("p",
     "Ogni scena viene verificata misurando la metrica percettiva (VMAF, XPSNR o SSIM) sull'output rispetto al sorgente, calcolando sia il valore medio sia il p5 (percentile 5, caso peggiore). Un tentativo è accettato quando la media raggiunge il target, il p5 supera la soglia adattiva e il floor di bitrate (se abilitato) è rispettato. Nel primo tentativo la tolleranza sulla media è di 0.40 punti se il target è < 96, altrimenti 0.25; dal secondo tentativo in poi la soglia sulla media è esatta. Tutti i punteggi sono su scala 0-100.",
     "Each scene is verified by measuring the perceptual metric (VMAF, XPSNR or SSIM) on the output against the source, computing both the mean and the p5 (5th percentile, worst case). An attempt is accepted when the mean reaches the target, the p5 passes the adaptive threshold, and the bitrate floor (when enabled) is met. On the first attempt the mean tolerance is 0.40 points when the target is below 96, otherwise 0.25; from the second attempt on the mean threshold is exact. All scores are on a 0-100 scale."),
    ("p",
     "La soglia sul p5 è adattiva: si amplia a target - 4.0 quando la media supera già il target di almeno 2 punti, altrimenti è target - 0.2 nel primo tentativo e target negli altri. Questa regola gestisce il paradosso VMAF delle scene con sfondo nero e testo bianco (titoli di coda, fade-to-black): su questi frame anche una variazione di una sola gradazione di luminanza fa crollare il p5 della metrica anche se la qualità visiva percepita resta invariata; senza la soglia adattiva, il loop continuerebbe a ritentare inutilmente e ad alzare il bitrate per frame che in realtà sono perfetti. La condizione media >= target + 2.0 garantisce che il rilassamento sul p5 scatti solo quando l'intero contenuto è già sopra l'obiettivo.",
     "The p5 threshold is adaptive: it widens to target - 4.0 when the mean already exceeds the target by at least 2 points, otherwise it is target - 0.2 on the first attempt and target on subsequent attempts. This rule handles the VMAF black-screen / white-text paradox (end credits, fade-to-black): on such frames even a one-step luma change drops the metric's p5 even though perceived visual quality stays unchanged; without the adaptive threshold the loop would keep retrying pointlessly and inflate the bitrate for frames that are actually perfect. The mean >= target + 2.0 condition ensures the p5 relaxation only kicks in once the whole content is already above target."),
    ("p",
     "Il loop chiuso abbassa il CRF (cioè aggiunge dati) ad ogni retry finché non raggiunge il target, fino a un massimo di 12 retry (13 tentativi totali) oppure al CRF floor di 14. Il floor a CRF 14 corrisponde a una compressione quasi lossless: su frame molto complessi o problematici, scendere ulteriormente sotto 14 gonfierebbe il bitrate oltre quello del sorgente senza un miglioramento percepibile significativo, quindi il loop si ferma lì conservando comunque il tentativo migliore (il punteggio più alto). Quando il clamp al floor produce lo stesso CRF corrente, il loop si interrompe per non ricodificare file identici.",
     "The closed loop lowers the CRF (i.e. increases data) on every retry until it reaches the target, up to a maximum of 12 retries (13 attempts in total) or the CRF floor of 14. A floor at CRF 14 corresponds to near-lossless compression: on very complex or pathological frames, going further below 14 would inflate the bitrate beyond that of the source without any meaningful perceived improvement, so the loop stops there while still keeping the best attempt (highest score). When clamping at the floor would reproduce the current CRF, the loop stops instead of re-encoding identical files."),
    ("p",
     "La qualità target viene mappata in un CRF tramite quality_to_crf(q) = (60.0 - q * 0.3) clampato tra 14 e 52 e troncato all'intero. Qualità target più alte -> CRF più bassi (meno compressione): 99 -> CRF 30, 90 -> CRF 33, 85 -> CRF 34, 70 -> CRF 39. Il CRF non è uniforme: i CRF per scena sono derivati dalla complessità del contenuto (bitrate + segnali di complessità), quindi le scene complesse partono da un CRF più alto rispetto a quelle piatte.",
     "The target quality maps to a CRF via quality_to_crf(q) = (60.0 - q * 0.3) clamped to 14-52 and truncated to an integer. Higher targets -> lower CRF (less compression): 99 -> CRF 30, 90 -> CRF 33, 85 -> CRF 34, 70 -> CRF 39. The CRF is not flat: per-scene CRFs are derived from content complexity (bitrate + complexity signals), so complex scenes start at a higher CRF than flat ones."),
    ("p",
     "Warm-start tra i chunk: dal terzo chunk in poi il CRF iniziale non riparte dal CRF base ma dalla media degli ultimi 6 CRF vincenti, corretta con l'offset di complessità della scena. Se il primo tentativo di un chunk supera già il target di oltre 1.5 punti VMAF, il CRF registrato viene alzato di 2-4 punti in modo proporzionale all'overshoot, così la media mobile raggiunge il CRF ottimale in pochi chunk. Il CRF iniziale è solo un warm-start: il loop chiuso lo aggiusta.",
     "Cross-chunk warm-start: from the third chunk on, the initial CRF does not restart from the base CRF but from the mean of the last 6 winning CRFs, adjusted by the scene's complexity offset. If a chunk's first attempt already overshoots the target by more than 1.5 VMAF points, the recorded CRF is raised by 2-4 points proportional to the overshoot, so the rolling average reaches the optimal CRF within a few chunks. The initial CRF is only a warm-start; the closed loop adjusts it."),
     ("p",
      "Due meccanismi completano il warm-start. Primo: gli offset di grana pellicola e di scena scura (somma dei due fattori) abbassano il CRF iniziale solo durante il warm-up del job (finche' la storico cumulativo dei CRF vincenti e' sotto 10); dopo, la media mobile porta gia' in se' il contributo dei chunk grain/dark e riapplicarli sommerebbe due volte, con il collasso del CRF iniziale osservato sui batch notturni. Secondo: il probe verso l'alto - se il primo tentativo di un chunk supera il target di almeno 3 punti di media e 1.5 di p5, il chunk viene ricodificato a CRF +5 (+6 sull'overshoot estremo) e promosso quando l'encode piu' leggero passa comunque l'accettazione: recupera i bit in eccesso dei chunk in overshoot senza toccare il loop di retry. Il report riassume il ledger con la riga \"Upward probes: X run, Y promoted\".",
      "Two mechanisms complete the warm-start. First: the film-grain and dark-scene offsets (the sum of the two factors) lower the initial CRF only during the job's warm-up (while the cumulative ledger of winning CRFs is below 10); afterwards the rolling average already carries the grain/dark chunks' contribution, and re-applying the offsets would double-count it, with the initial-CRF collapse observed on the nightly batches. Second: the upward probe - when a chunk's first attempt exceeds the target by at least 3 mean points and 1.5 p5 points, the chunk is re-encoded at CRF +5 (+6 on extreme overshoot) and promoted when the lighter encode still passes acceptance: it recovers the excess bits of overshooting chunks without touching the retry loop. The report summarizes the ledger with the line \"Upward probes: X run, Y promoted\"."),
    ("p",
     "Quando la scena presenta un elevato livello di grana pellicola (grain >= 15) insieme a un target di qualità alto (>= 94.0), il CRF di warm-start iniziale viene abbassato di 3 punti (o di 4 punti quando la grana è molto elevata, >= 22, e il target è ancora più alto, >= 95.0), con clamp al floor di CRF 14. Questo fa partire il loop chiuso da una compressione più vicina al lossless, riducendo i retry su scene molto rumorose. Quando grain < 15 o target < 94.0 il CRF iniziale resta invariato.",
     "When a scene carries a high film-grain level (grain >= 15) together with a high quality target (>= 94.0), the initial warm-start CRF is lowered by 3 points (or by 4 points when the grain is very heavy, >= 22, and the target is even higher, >= 95.0), clamped to the CRF 14 floor. This makes the closed loop start closer to lossless and burn fewer retries on very noisy scenes. When grain < 15 or target < 94.0 the initial CRF is left unchanged."),
    ("p",
     "Il floor di bitrate (se abilitato) impedisce di comprimere eccessivamente contenuti semplici o a basso dettaglio: l'output non scende al di sotto della percentuale impostata del bitrate medio del sorgente (min_bitrate_fraction = floor_pct / 100). Utile da abilitare quando si vogliono evitare artefatti su gradienti scuri, animazione pulita o altre scene a bassa varianza che altrimenti verrebbero compressi troppo; non va abilitato se il contenuto è già complexes e si vuole il massimo rapporto di compressione. Il floor è soprattutto consigliato per sorgenti di bassa risoluzione o di bassa qualità (480p e inferiore, DVD, catture TV già compressa): il modello VMAF predefinito è calibrato su contenuti 1080p e, prima del confronto, riscala le sorgenti più piccole, quindi su questi file può riportare punteggi alti anche quando l'output è minuscolo e visivamente scadente; in quei casi il floor di bitrate è la garanzia che il risultato resti utilizzabile. Con sorgenti HD/FullHD normali il target di qualità del loop chiuso è invece affidabile da solo.",
     "The bitrate floor (when enabled) prevents over-compressing simple or low-detail content: the output does not drop below the set percentage of the source average bitrate (min_bitrate_fraction = floor_pct / 100). It is useful to enable when you want to avoid artifacts on dark gradients, clean animation or other low-variance scenes that would otherwise be compressed too much; do not enable it when the content is already complex and you want the maximum compression ratio. The floor is especially recommended for low-resolution or low-quality sources (480p and below, DVDs, already-compressed TV captures): the default VMAF model is calibrated on 1080p content and rescales smaller sources before comparing, so on those files it can report high scores even when the output is tiny and visually poor; there the bitrate floor is what keeps the result usable. With normal HD/FullHD sources the closed-loop quality target is reliable on its own."),
    ("code",
     "Modello VMAF per tipo di sorgente (metrica Auto):\n  SD 480p e sotto (< 576 righe)    -> XPSNR (scala dB), nessun modello VMAF\n  HD 720p/1080p, <= 55 fps         -> vmaf_v1.0.16_3d0h          (target default 92)\n  HD 720p/1080p, > 55 fps          -> vmaf_v1.0.16_hfr_3d0h      (target default 92)\n  UHD 2160p, <= 55 fps             -> vmaf_v1.0.16_3d0h_2160     (target default 102, scala ~110)\n  UHD 2160p, > 55 fps              -> vmaf_v1.0.16_hfr_3d0h_2160 (target default 102)\n  HDR (PQ/HLG), HD o HFR           -> hdr_vmaf_v1.1.8_3d0h       (target default 92)\n  HDR (PQ/HLG), UHD                -> hdr_vmaf_v1.1.8_3d0h_2160  (target default 102, scala ~110)\nMetrica VMAF manuale: stesso gruppo di modelli del sorgente (come Auto); il default per modello (92/102) vale finche il target non viene toccato.\nLa misurazione SDR usa il libvmaf integrato nel ffmpeg in dotazione (in memoria, frame accoppiati per indice via setpts=N/TB);\ni modelli HDR passano dal CLI Netflix VMAF v3.2.1, unica build con zimg richiesto dalla conversione ICtCp dei modelli hdr v1.1.8.\nUn'analisi codec-aware in bits-per-pixel della sorgente limita inoltre il deep sweep del CRF: le sorgenti gia compresse\n(giudicate sul bitrate equivalente H.264) si fermano prima di comprare dimensione invece di qualita, e --dry-run avvisa\nquando il target richiesto supera cio che la sorgente puo ricompensare. Il default 92 vale solo finche il target non e stato toccato: dopo, il tuo valore prevale e viene salvato.",
     "VMAF model per source type (Auto metric):\n  SD 480p and below (< 576 lines)  -> XPSNR (dB scale), no VMAF model\n  HD 720p/1080p, <= 55 fps         -> vmaf_v1.0.16_3d0h          (default target 92)\n  HD 720p/1080p, > 55 fps          -> vmaf_v1.0.16_hfr_3d0h      (default target 92)\n  UHD 2160p, <= 55 fps             -> vmaf_v1.0.16_3d0h_2160     (default target 102, scale ~110)\n  UHD 2160p, > 55 fps              -> vmaf_v1.0.16_hfr_3d0h_2160 (default target 102)\n  HDR (PQ/HLG), HD or HFR          -> hdr_vmaf_v1.1.8_3d0h       (default target 92)\n  HDR (PQ/HLG), UHD                -> hdr_vmaf_v1.1.8_3d0h_2160  (default target 102, scale ~110)\nManual VMAF metric: the same per-source model family as Auto; the per-model default (92/102) applies until the target is touched.\nSDR measurement runs through the libvmaf built into the bundled ffmpeg (in memory, frames paired by index via setpts=N/TB);\nthe HDR models run through the Netflix VMAF CLI v3.2.1, the only build carrying the zimg their ICtCp conversion requires.\nA codec-aware bits-per-pixel analysis of the source also caps the deep CRF sweep: already-compressed sources (judged on\ntheir H.264-equivalent bitrate) stop before buying size instead of quality, and --dry-run warns when the requested\ntarget exceeds what the source can reward. The 92 default applies only until the target is touched: afterwards your value wins and is saved."),

    ("h", "6. Grano pellicola", "6. Film grain"),
    ("p",
     "L'opzione Film grain aggiunge sintetizzazione di noise alla codifica SVT-AV1. In modo Auto (ISO), il livello di grana viene stimato per scena dall'analisi del rumore e applicato dinamicamente per scena. In modo Fixed, un livello costante (1-35) viene usato per tutte le scene. Off disattiva la sintesi.",
     "The Film grain option adds noise synthesis to the SVT-AV1 encoding. In Auto (ISO) mode, the grain level is estimated per scene from noise analysis and applied dynamically per scene. In Fixed mode, a constant level (1-35) is used for all scenes. Off disables synthesis."),
    ("p",
     "Calibrazione (modo Auto): il livello è stimato dal rumore spaziale ad alta frequenza misurato via SSIM rispetto a una copia sfocata (Gaussian blur) dei frame del riferimento, al percentile 25 (più alto = più rumoroso). Bande di calibrazione: rumore < 0.25 -> livello 0; 0.25-0.55 -> livello 4-8; 0.55-1.10 -> livello 10-18; >= 1.10 -> livello 20-35 (limitato a 35).",
     "Calibration (Auto mode): the level is estimated from high-frequency spatial noise measured via SSIM against a Gaussian-blurred copy of the reference frames, at the 25th percentile (higher = noisier). Calibration bands: noise < 0.25 -> level 0; 0.25-0.55 -> level 4-8; 0.55-1.10 -> level 10-18; >= 1.10 -> level 20-35 (capped at 35)."),

    ("h", "7. Nominazione dell'output", "7. Output naming"),
    ("p",
     "Il nome dell'output generato automaticamente dipende dall'opzione 'Add .av1 suffix' (campo add_av1_suffix, default falso). Con il suffisso attivo (o quando l'output si sovrapporrebbe al file sorgente nella stessa cartella), il file viene nominato <nome_sorgente>.av1.<contenitore> (es. video.av1.mkv); altrimenti <nome_sorgente>.<contenitore> (es. video.mkv). Il marcatore '.av1.' serve sia a distinguere gli output sia a farli riconoscere come già codificati nelle scansioni successive della coda.",
     "The auto-generated output name depends on the 'Add .av1 suffix' option (field add_av1_suffix, default false). When the suffix is on (or when the output would overwrite the source file in the same folder), the file is named <source_name>.av1.<container> (e.g. video.av1.mkv); otherwise <source_name>.<container> (e.g. video.mkv). The '.av1.' marker both distinguishes outputs and lets later queue scans recognize them as already encoded."),
    ("h", "Esempi", "Examples"),
    ("code",
     "# 'Add .av1 suffix' OFF, output in una cartella diversa:\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\out\\trip.mp4\n"
     "# 'Add .av1 suffix' attivo:\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\out\\trip.av1.mp4\n"
     "# Collisione nella stessa cartella (suffisso OFF, l'output coinciderebbe con il percorso sorgente):\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\videos\\trip.av1.mp4  (marcatore aggiunto automaticamente)\n"
     "# Cambio contenitore (Format = mkv, suffisso OFF):\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\out\\trip.mkv",
     "# 'Add .av1 suffix' OFF, output in a different folder:\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\out\\trip.mp4\n"
     "# 'Add .av1 suffix' ON:\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\out\\trip.av1.mp4\n"
     "# Same-folder collision (suffix OFF, output would equal the source path):\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\videos\\trip.av1.mp4  (marker added automatically)\n"
     "# Container change (Format = mkv, suffix OFF):\n"
     "  source:  D:\\videos\\trip.mp4   ->  output: D:\\out\\trip.mkv"),

    ("h", "8. Uso dalla riga di comando", "8. Command-line usage"),
    ("p",
     "Per eseguire l'applicazione senza GUI usare --cli. Tutte le opzioni omesse vengono ereditate da settings.json. Ctrl+C annulla la coda uccidendo i processi ffmpeg attivi; la coda resta salvata per --resume. Codici di uscita: 0 = tutte le codifiche riuscite, 1 = errore o cancellazione.",
     "To run the application without GUI use --cli. All unspecified options inherit defaults from settings.json. Ctrl+C cancels the queue, killing active ffmpeg children; the queue stays persisted for --resume. Exit codes: 0 = all successful, 1 = error or cancellation."),
    ("opt", "-i, --input <PATH>\nFile video, cartella Blu-ray (BDMV) o cartella (scansione ricorsiva); ripetibile. Gli argomenti posizionali sono anche trattati come input. Una cartella Blu-ray viene codificata come unico titolo (vedi la sezione \"Blu-ray folder (BDMV)\").",
     "-i, --input <PATH>\nVideo file, Blu-ray folder (BDMV) or directory (recursive scan); repeatable. Positional arguments are also treated as inputs. A Blu-ray folder is encoded as a single title (see the \"Blu-ray folder (BDMV)\" section)."),
    ("opt", "-o, --output <PATH>\nUn unico file output (per un solo input), oppure la cartella di output di batch se l'input è una cartella o più file.",
     "-o, --output <PATH>\nSingle output file (for one input), or the batch output directory when the input is a directory or multiple files."),
    ("opt", "--resume\nContinua la coda persistente (queue_state.json accanto all'eseguibile).",
     "--resume\nContinue the persisted queue (queue_state.json next to the executable)."),
     ("opt",
      "--dry-run\nEsegue probe, rilevamenti e pianificazione senza codificare: per ogni file stampa un riepilogo (percorso output, encoder/preset, VMAF effettivo, tracce esterne da muxare, spazio su disco) ed esce con codice 0. Per le cartelle Blu-ray riporta anche la radice BD (2D/3D), la tabella completa delle playlist con la selezione risolta e il probe dei flussi attraverso l'URL bluray:.",
      "--dry-run\nRuns probing, detection and planning without encoding: prints a per-file summary (output path, encoder/preset, effective VMAF, external tracks to mux, disk space) and exits 0. For Blu-ray folders it additionally reports the BD root (2D/3D), the full playlist table with the resolved selection, and the stream probe through the bluray: URL."),
    ("opt", "--format <original|mp4|mkv|webm|m4v>\nContenitore di output (default: original = mantiene l'estensione della sorgente).",
     "--format <original|mp4|mkv|webm|m4v>\nOutput container (default: original = keep source extension)."),
    ("opt", "--encoder <id>\nCodificatore (default: da settings.json).",
     "--encoder <id>\nEncoder (default: from settings.json)."),
    ("opt", "--preset <0..7|Slow|Quality|Balanced|Balanced+|Medium|Fast|Very Fast|Ultra Fast>\nPreset del codificatore: indice 0-7 oppure etichetta del tier (accetta anche 'balanced_plus'; default: 3 = Balanced+).",
     "--preset <0..7|Slow|Quality|Balanced|Balanced+|Medium|Fast|Very Fast|Ultra Fast>\nEncoder preset: tier index 0-7 or tier label (also accepts 'balanced_plus'; default: 3 = Balanced+)."),
    ("opt", "--target <FLOAT>\nQualità target, 70.0-99.0 (default: da settings.json).",
     "--target <FLOAT>\nTarget quality, 70.0-99.0 (default: from settings.json)."),
    ("opt", "--metric <vmaf|xpsnr|ssim>\nMetrica di qualità (default: da settings.json).",
     "--metric <vmaf|xpsnr|ssim>\nQuality metric (default: from settings.json)."),
    ("opt", "--floor <PCT>\nFloor minimo percentuale del bitrate (abilita il floor; default: da settings.json).",
     "--floor <PCT>\nMinimum bitrate floor percent (enables floor; default: from settings.json)."),
    ("opt", "--seek-lookback <S>\nSecondi di look-back prima dell'inizio di un chunk durante l'estrazione dei riferimenti (default: 10).",
     "--seek-lookback <S>\nSeconds to look back before a chunk's start when extracting references (default: 10)."),
    ("opt", "--workers <auto|N>\nWorker paralleli: auto (scelto in base a CPU e risoluzione) o un numero fisso tra 1 e 8 (default: da settings.json).",
     "--workers <auto|N>\nParallel workers: auto (resolution-aware default) or a fixed number between 1 and 8 (default: from settings.json)."),
    ("opt", "--film-grain <N>\nLivello fisso di grana pellicola N (0 disattiva, gamma 1-35).",
     "--film-grain <N>\nFixed film-grain level of N (0 disables, range 1-35)."),
    ("opt", "--10bit / --8bit\nForza codifica 10-bit (yuv420p10le) o 8-bit (yuv420p).",
     "--10bit / --8bit\nForce 10-bit (yuv420p10le) or 8-bit (yuv420p) encoding."),
     ("opt", "--stereo-3d <auto|off|sbs|tab>\nModalità 3D: auto (rilevamento automatico SBS/TAB), off (2D) o impositione forzata sbs/tab (alias: 2d, side-by-side, ou/over-under).",
      "--stereo-3d <auto|off|sbs|tab>\n3D mode: auto (SBS/TAB auto-detection), off (2D) or forced sbs/tab imposition (aliases: 2d, side-by-side, ou/over-under)."),
      ("opt", "--bd-playlist <N|auto>\nPlaylist da codificare per una cartella Blu-ray (ad es. 888 per 00888.mpls); 'auto' (default) seleziona la playlist più ricca di tracce (il film principale).",
       "--bd-playlist <N|auto>\nPlaylist to encode for a Blu-ray folder (e.g. 888 for 00888.mpls); 'auto' (default) selects the richest playlist (the main movie)."),
      ("opt", "--langs <CODES>\nLista di codici lingua separati da virgola da conservare (es. ita,eng): disattiva 'Keep all' e filtra tracce audio e sottotitolo di tutta la run.",
       "--langs <CODES>\nComma-separated language codes to keep (e.g. ita,eng): disables 'Keep all' and filters audio and subtitle tracks for the whole run."),
      ("opt", "--no-chapters\nNon copiare i capitoli nell'output.",
       "--no-chapters\nDo not copy chapters into the output."),
      ("opt", "--no-attachments\nNon copiare gli attachment (font, copertine) nell'output.",
       "--no-attachments\nDo not copy attachments (fonts, cover art) into the output."),
    ("opt", "--no-av1-suffix\nNon aggiungere il suffisso .av1 al nome di output auto-generato.",
     "--no-av1-suffix\nDo not append the .av1 suffix to auto-generated output names."),
    ("opt", "--no-skip-existing\nRicodifica anche se l'output esiste già.",
     "--no-skip-existing\nRe-encode even if the output file already exists."),
    ("opt", "-h, --help\nMostra questo aiuto ed esce.",
     "-h, --help\nShow this help and exit."),
    ("code", "chunk-encoder --cli -i video.mp4 -o out.mp4", "chunk-encoder --cli -i video.mp4 -o out.mp4"),
    ("code", "chunk-encoder --cli -i ./videos -o ./encoded --encoder libsvtav1 --preset fast --target 90", "chunk-encoder --cli -i ./videos -o ./encoded --encoder libsvtav1 --preset fast --target 90"),
    ("code", "chunk-encoder --cli --resume --no-skip-existing", "chunk-encoder --cli --resume --no-skip-existing"),
     ("code", "chunk-encoder --cli -i \"C:\\Movies\\Movie_Name\" --bd-playlist 888 -o out.mkv   # cartella Blu-ray, playlist principale", "chunk-encoder --cli -i \"C:\\Movies\\Movie_Name\" --bd-playlist 888 -o out.mkv   # Blu-ray folder, main playlist"),

    ("h", "9. Impostazioni (settings.json)", "9. Settings (settings.json)"),
    ("p", "Le impostazioni sono salvate in settings.json accanto all'eseguibile. Di seguito un esempio completo del file:",
     "Settings are saved in settings.json next to the executable. Below is a complete example of the file:"),
    ("code", JSON_EXAMPLE, JSON_EXAMPLE),
    ("p", "I singoli campi sono:", "The individual fields are:"),
    ("opt", "format_idx\nIndice del contenitore (0=Original, 1=mp4, 2=mkv, 3=webm, 4=m4v). Default: 0 (Original).",
     "format_idx\nContainer index (0=Original, 1=mp4, 2=mkv, 3=webm, 4=m4v). Default: 0 (Original)."),
    ("opt", "encoder_idx\nIndice del codificatore nella lista (vedi 'Codificatori disponibili').",
     "encoder_idx\nEncoder index in the list (see 'Available encoders')."),
    ("opt", "preset_idx\nIndice del preset tra 0 e 7 (0=Slow, 1=Quality, 2=Balanced, 3=Balanced+, 4=Medium, 5=Fast, 6=Very Fast, 7=Ultra Fast). Default: 3 (Balanced+).",
     "preset_idx\nPreset index from 0 to 7 (0=Slow, 1=Quality, 2=Balanced, 3=Balanced+, 4=Medium, 5=Fast, 6=Very Fast, 7=Ultra Fast). Default: 3 (Balanced+)."),
    ("opt", "workers\nNumero di worker paralleli: 0 = Auto (scelto automaticamente in base ai thread CPU e alla risoluzione), oppure un valore fisso tra 1 e 8. Default: Auto.",
     "workers\nNumber of parallel workers: 0 = Auto (selected automatically based on CPU threads and resolution), or a fixed value between 1 and 8. Default: Auto."),
     ("opt", "stereo_3d_mode\nModalità 3D: \"auto\" (default), \"off\", \"sbs\" o \"tab\". Corrisponde al menu a tendina 3D Mode dell'interfaccia e al flag CLI --stereo-3d.",
      "stereo_3d_mode\n3D mode: \"auto\" (default), \"off\", \"sbs\" or \"tab\". Mirrors the GUI 3D Mode dropdown and the --stereo-3d CLI flag."),
    ("opt", "metric_idx\nIndice della metrica (0=VMAF, 1=XPSNR, 2=SSIM). Default: rilevata automaticamente.",
     "metric_idx\nMetric index (0=VMAF, 1=XPSNR, 2=SSIM). Default: auto-detected."),
    ("opt", "target_quality\nQualità target (70-110, default 94.0).",
     "target_quality\nTarget quality (70-110, default 94.0)."),
    ("opt", "film_grain_mode\nModalità grana pellicola: \"Auto\" (default), \"Off\", o {\"Fixed\": N}.",
     "film_grain_mode\nFilm grain mode: \"Auto\" (default), \"Off\", or {\"Fixed\": N}."),
    ("opt", "film_grain_level\nLivello fisso di grana pellicola (1-35, default 8).",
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
    ("opt", "add_av1_suffix\nAggiunge il marcatore .av1 al nome di output auto-generato (default false).",
     "add_av1_suffix\nAdds the .av1 marker to auto-generated output names (default false)."),
    ("opt", "skip_existing\nSalta se l'output esiste già (default true; vedi sezione 4 per la semantica del salto).",
     "skip_existing\nSkip if the output file already exists (default true; see section 4 for skip semantics)."),
    ("opt", "save_log\nSalva il log completo dell'operazione in <output>.log (default false).",
     "save_log\nSave the full job log to <output>.log (default false)."),
    ("opt", "hide_ffmpeg_cmds\nFiltra i comandi ffmpeg/ffprobe dalla vista della console (default true).",
     "hide_ffmpeg_cmds\nFilter ffmpeg/ffprobe command lines off the console view (default true)."),
    ("opt", "audio_codec_idx\nIndice del codec audio nel remux (0=Copy, 1=Opus 128k, 2=Opus 96k). Default: 0 (Copy).",
     "audio_codec_idx\nIndex of the audio codec for remuxing (0=Copy, 1=Opus 128k, 2=Opus 96k). Default: 0 (Copy)."),
     ("opt",
     "track_filter\nFiltro tracce globale persistito in settings.json: \"keep_all\" (default true), \"langs\" (lingue mantenute quando keep_all è false), \"chapters\" e \"attachments\" (default true). Si modifica dal menu Tracks (sezione 2); le selezioni per-item sono salvate in queue_state.json.",
     "track_filter\nThe global stream filter persisted in settings.json: \"keep_all\" (default true), \"langs\" (languages kept when keep_all is false), \"chapters\" and \"attachments\" (default true). Edit it from the Tracks menu (section 2); per-item selections are saved in queue_state.json."),
     ("opt",
     "crash.log\nSe l'applicazione va in panic, il messaggio, la posizione nel codice e il backtrace vengono aggiunti a crash.log accanto all'eseguibile: il crash resta diagnosticabile anche in esecuzione headless (CLI).",
     "crash.log\nWhen the application panics, the message, the code location and the backtrace are appended to crash.log next to the executable, so crashes stay diagnosable even in headless (CLI) runs."),
]


class ManualPDF(FPDF):
    """FPDF subclass adding a footer with the app version and page number."""

    def footer(self):
        self.set_y(-16)
        self.set_font(F_REG, "", 8)
        self.set_text_color(*DIM)
        self.cell(0, 8, f"ChunkEncoder v{VERSION}  —  {self.page_no()}", align="C")
        self.set_text_color(0, 0, 0)


def main(lang, out_path):
    pdf = ManualPDF(unit="pt", format="A4")
    pdf.set_auto_page_break(auto=False)
    if USE_TTF:
        pdf.add_font(F_REG, "", REG)
        pdf.add_font(F_REG, "B", BOLD)
    if MONO:
        pdf.add_font(F_MONO, "", MONO)

    MARGIN = float(os.environ.get("MANUAL_MARGIN", "30"))
    content_w = pdf.w - 2 * MARGIN
    top = 40.0
    bottom = pdf.h - 30.0
    state = {"y": top}

    # fpdf2 >= 2.7 TOC support: a placeholder page is reserved where the table of
    # contents will be rendered from the sections registered via start_section().
    has_toc = hasattr(pdf, "insert_toc_placeholder") and hasattr(pdf, "start_section")

    def render_toc(pdf_, sections):
        pdf_.set_font(F_REG, "", 10)
        for sec in sections:
            pdf_.set_x(MARGIN)
            pdf_.cell(content_w, 16, sec.name, new_x="LMARGIN", new_y="NEXT")

    def new_page():
        pdf.add_page()
        # Every page starts at the top margin; the old page_no()==1 conditional had
        # the same value in both branches (leftover from an earlier layout scheme).
        state["y"] = top

    pdf.add_page()
    state["y"] = top
    pdf.set_xy(MARGIN, 18.0)
    pdf.set_font(F_REG, "B", 20)
    pdf.set_text_color(*ACCENT)
    pdf.cell(content_w, 24, "ChunkEncoder")
    pdf.set_text_color(0, 0, 0)
    pdf.set_xy(MARGIN, 42.0)
    pdf.set_font(F_REG, "", 11)
    pdf.cell(content_w, 14, "Manuale d'uso" if lang == "it" else "User manual")
    pdf.set_xy(MARGIN, 56.0)
    pdf.set_font(F_REG, "", 10)
    pdf.cell(content_w, 12, f"Versione {VERSION}" if lang == "it" else f"Version {VERSION}")
    state["y"] = 78.0
    # cell() does not advance y by default in fpdf2 2.9; move the cursor explicitly so
    # the TOC placeholder is inserted below the title block instead of over it.
    pdf.set_y(78.0)

    if has_toc:
        # Reserve a page for the table of contents; fpdf2 fills it at output() time
        # from the sections registered via start_section(). Content then continues
        # on the page after the reserved one.
        try:
            pdf.insert_toc_placeholder(render_toc)
            # Let the body flow on right below the TOC on the same page instead of
            # forcing a break (fpdf2's placeholder mechanism would otherwise leave
            # a blank page behind).
            state["y"] = pdf.get_y() + 24.0
        except Exception:
            has_toc = False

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

    def ensure(h):
        """Page-break before drawing a block that does not fit (blocks stay atomic)."""
        if state["y"] + h > bottom and state["y"] > top:
            pdf.add_page()
            state["y"] = top

    def block_height(kind_, text_, it_text=None):
        """Height the ensure() fit-check uses for one cell, excluding the inter-block
        gap, so the heading widow-control and the block's own ensure() agree. The
        +1-line slack absorbs the gap between the word-based line estimate and fpdf's
        real wrapping, so headings are never left stranded by an under-estimate."""
        if kind_ == "h":
            # leading + heading line + post-heading advance + gap
            return 10.0 + 13.0 * 1.45 + 2.0 + 7.0
        if kind_ == "img":
            # The path is language-independent: prefer the Italian cell's first line.
            base = it_text if it_text else text_
            rel, _, cap = base.partition("\n")
            if not rel.lower().endswith(".png"):
                # text_ carried a caption without a path (EN layout): recover it.
                rel, _, cap = (it_text or "").partition("\n")
            img_path = rel if os.path.isabs(rel) else os.path.join(HERE, rel)
            img_h = 0.0
            try:
                from PIL import Image
                with Image.open(img_path) as im:
                    iw, ih = im.size
                img_h = content_w * ih / iw
            except OSError:
                img_h = 120.0
            cap_h = (est_lines(cap, content_w) * 8.5 * 1.35 + 6.0) if cap else 0.0
            # image height + 4pt gap + caption + 6pt trailing gap
            return img_h + cap_h + 10.0
        if kind_ == "code":
            return (est_lines(text_, content_w - 12.0) + 1.0) * 8.5 * 1.45 + 8.0
        if kind_ == "opt":
            label, _, desc = text_.partition("\n")
            n = est_lines(label, content_w) + (est_lines(desc, content_w - 14.0) if desc else 0)
            return (n + 1.0) * 10.0 * 1.45 + 6.0
        return (est_lines(text_, content_w) + 1.0) * 10.0 * 1.45

    for ci, (kind, it, en) in enumerate(CELLS):
        text = it if lang == "it" else en
        lh_mult = 1.45
        if kind == "h":
            fs = 13.0
            gap = 7.0
        elif kind == "code":
            fs = 8.5
            gap = 6.0
        else:
            fs = 10.0
            gap = 4.0
        line_h = fs * lh_mult

        if kind == "h":
            # Extra leading above section headings so they read as separators: more
            # space before the heading than after it.
            state["y"] += 10.0
            # Widow control: a heading must not be stranded at the bottom of a page.
            # Blocks are atomic, so the heading only stays if the ENTIRE following
            # block fits after it; otherwise the heading moves to the next page too.
            # The sum mirrors exactly what the next block's own ensure() will check.
            keep = 10.0 + line_h + 2.0 + gap
            if ci + 1 < len(CELLS):
                nk, nit, nen = CELLS[ci + 1]
                ntext = nit if lang == "it" else nen
                keep += block_height(nk, ntext, it_text=nit)
            if os.environ.get("MANUAL_DEBUG"):
                print(f"[{lang}] heading {text[:30]!r} y={state['y']:.0f} keep={keep:.0f} bottom={bottom:.0f} break={state['y']+keep>bottom and state['y']>top}")
            ensure(keep)
            pdf.set_y(state["y"])
            pdf.set_font(F_REG, "B", fs)
            pdf.set_text_color(*ACCENT)
            # fpdf2 2.9 cell() defaults to new_y=YPos.TOP (y stays put), which made the
            # following block overlap the heading; advance explicitly to the next line.
            pdf.cell(content_w, line_h, text, new_x="LMARGIN", new_y="NEXT")
            pdf.set_text_color(0, 0, 0)
            state["y"] = pdf.get_y() + 2.0
            if has_toc:
                try:
                    pdf.start_section(text)
                except Exception:
                    pass
            state["y"] += gap
            continue

        if kind == "img":
            # ("img", "<path>\n<caption>"): embed the PNG at full content width and
            # print the caption below in small grey text. The path is language-
            # independent, so it is always taken from the Italian cell; the caption
            # comes from the selected language. Path resolves relative to this script.
            rel_it = CELLS[ci][1].partition("\n")[0]
            # IT cells carry "<path>\n<caption>"; EN cells carry the caption only
            # (the path is language-independent), so fall back to the whole text.
            caption = text.partition("\n")[2] or text
            img_path = rel_it if os.path.isabs(rel_it) else os.path.join(HERE, rel_it)
            if os.path.exists(img_path):
                from PIL import Image
                with Image.open(img_path) as im:
                    iw, ih = im.size
                img_w = content_w
                img_h = img_w * ih / iw
                cap_h = (est_lines(caption, content_w) * 8.5 * 1.35 + 6.0) if caption else 0.0
                ensure(img_h + cap_h + 8.0)
                y0 = state["y"]
                pdf.set_y(y0)
                pdf.image(img_path, x=MARGIN, y=y0, w=img_w)
                # fpdf2's image() with an explicit y does NOT advance the cursor, so
                # track the position from y0 ourselves; otherwise the caption would
                # be drawn on top of the image.
                state["y"] = y0 + img_h + 4.0
                if caption:
                    pdf.set_y(state["y"])
                    pdf.set_font(F_REG, "", 8.5)
                    pdf.set_text_color(*DIM)
                    pdf.multi_cell(content_w, 8.5 * 1.35, caption)
                    state["y"] = pdf.get_y() + 6.0
                    pdf.set_text_color(0, 0, 0)
            continue

        if kind == "code":
            n = est_lines(text, content_w - 12.0)
            h = n * line_h + 8.0
            ensure(h)
            pdf.set_y(state["y"])
            pdf.set_font(F_MONO, "", fs)
            pdf.set_fill_color(*CODE_BG)
            pdf.set_x(MARGIN)
            pdf.multi_cell(content_w, line_h, text, fill=True)
            state["y"] = pdf.get_y() + gap
            continue

        if kind == "opt":
            label, _, desc = text.partition("\n")
            n_lab = est_lines(label, content_w)
            n_desc = est_lines(desc, content_w - 14.0) if desc else 0
            h = n_lab * line_h + n_desc * line_h + 6.0
            ensure(h)
            pdf.set_y(state["y"])
            pdf.set_font(F_REG, "B", fs)
            pdf.set_x(MARGIN)
            pdf.multi_cell(content_w, line_h, label)
            if desc:
                pdf.set_font(F_REG, "", fs)
                pdf.set_x(MARGIN + 14.0)  # hanging indent: description sits under the label
                pdf.multi_cell(content_w - 14.0, line_h, desc)
            state["y"] = pdf.get_y() + gap
            continue

        # kind == "p"
        n = est_lines(text, content_w)
        h = n * line_h
        ensure(h)
        pdf.set_y(state["y"])
        pdf.set_font(F_REG, "", fs)
        pdf.multi_cell(content_w, line_h, text)
        state["y"] = pdf.get_y() + gap

    pdf.output(out_path)
    print("pages:", len(pdf.pages))
    print("wrote:", out_path)


if __name__ == "__main__":
    out_dir = (
        os.path.realpath(os.path.expanduser(sys.argv[1]))
        if len(sys.argv) > 1
        else os.path.join(HERE, "assets")
    )
    # The argument is a free-form directory: resolve it before any listdir/remove
    # so a missing or non-directory path fails here with a clear message instead
    # of half-deleting through a stale join.
    if not os.path.isdir(out_dir):
        raise SystemExit(f"output directory not found: {out_dir}")
    # Versioned output names, read dynamically from Cargo.toml (see read_version()).
    # Remove stale manuals from older releases so only the current version remains.
    root = os.path.realpath(out_dir)
    for fn in os.listdir(out_dir):
        if fn.startswith("ChunkEncoder_Manual_v") and fn.endswith(".pdf") and f"_v{VERSION}_" not in fn:
            target = os.path.realpath(os.path.join(out_dir, fn))
            # Containment check: the argument is a free-form command-line path, so
            # only remove entries that resolve inside out_dir itself.
            if not target.startswith(root + os.sep):
                continue
            try:
                os.remove(target)
                print("removed stale manual:", fn)
            except OSError:
                pass
    main("it", os.path.join(out_dir, f"ChunkEncoder_Manual_v{VERSION}_IT.pdf"))
    main("en", os.path.join(out_dir, f"ChunkEncoder_Manual_v{VERSION}_EN.pdf"))
