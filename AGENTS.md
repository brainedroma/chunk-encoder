# Regole di Esecuzione e Gestione Reasoning (Local LLM)

1. **Reasoning breve e diretto:** Mantieni la fase di pensiero (Thought) sintetica, schematica e sotto le 300 parole. Non confrontare più di 2 approcci alternativi prima di agire: scegli subito la soluzione funzionante più semplice e testala.
2. **Niente one-liner PowerShell complessi:** Non scrivere mai one-liner lunghi o cicli byte-per-byte in PowerShell per analizzare file binari o grandi directory. Se serve un'analisi complessa su un eseguibile (es. `.exe` o `.dll`), usa tool nativi/veloci (`dumpbin`, `strings`, `cargo`, `rustc`) oppure crea un breve script `.ps1` temporaneo ed eseguilо.
3. **Limita l'output a schermo:** Ogni comando PowerShell o ricerca su file deve filtrare l'output (es. `| Select-Object -First 40` o `Select-String`) per non inondare il context window.
4. **Azione immediata:** Se un comando fallisce o è lento, non entrare in loop teorici sul perché: applica subito un'alternativa pratica al turno successivo.

# Conoscenze Specifiche Progetto — ChunkEncoder + ffmpeg

## Quircks del build ffmpeg usato
Binary: `%TEMP%\chunk_encoder\ffmpeg.exe` (estratto in runtime dalla cartella di lavoro; su Windows `%TEMP%` = `%LOCALAPPDATA%\Temp`). Questo build ha comportamenti particolari dei filtri che vanno a ricordare:
- `scale` con una sola dimensione fallisce ("Invalid size"): usa sempre scale a **due dimensioni allineata al pari**, es. `trunc(iw/2)*2:trunc(ih/2)*2`.
- Le **backslash** nei valori delle opzioni dei filtri rompono il parsing: preferisci percorsi relativi senza colon.
- Il label `[a]` unito a `-f null -` causa errore "unconnected"; spesso basta eliminarlo.
- I **percorsi assoluti con colon della drive letter** rompono le opzioni dei filtri (es. VMAF): usa `log_path` relativo (es. `vmaf_{seq}.json`).
- Struttura JSON VMAF reale: `{version,fps,frames:[{frameNum,metrics:{vmaf:<0..100>}}]}` — il punteggio è già su scala 0..100; leggi `frames[].metrics.vmaf`, non un array top-level "metrics".

## Muxer / container
- Un file `.m4v` fa scegliere a ffmpeg il muxer **IPoD** (restringente), che rifiuta AV1 (`Could not find tag for codec av1 in stream #0` → `Could not write header: Invalid argument`, exit −22). Soluzione: forza `-f mp4` quando l'output finisce in `.m4v` (MP4 e M4V condividono lo stesso layout MOV). Verificato via repro: encode OK, remux con `-f mp4` produce output valido.
- I sottotitoli (subrip/srt/ass) non hanno una tag MP4/M4V: `-c copy` fallisce alla scrittura dell'intestazione. MKV li accetta. Conserva i subtitle per-container con attempt di **degradazione graduale**: video+audio+subtitle → video+audio → video-only, finché uno riesce (vedi `join_and_remux` in `src/chunk_encode.rs`).
- Nota: gli attempt aggiuntivi appaiono come righe ffmpeg ripetute nel log; sono intenzionali (fallback), non un loop di errore.
