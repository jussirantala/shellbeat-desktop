//! User interface texts. The English text is the key; Finnish is the only translation.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    /// The system's first preferred language that is available, otherwise English.
    #[default]
    System,
    English,
    Finnish,
}

static USE_FINNISH: AtomicBool = AtomicBool::new(false);

/// Sets the language of every later [`tr`]; call it at startup and when the setting changes.
pub fn set_language(language: Language) {
    let finnish = match language {
        Language::System => prefers_finnish(sys_locale::get_locales()),
        Language::English => false,
        Language::Finnish => true,
    };
    USE_FINNISH.store(finnish, Ordering::Relaxed);
}

fn prefers_finnish(locales: impl Iterator<Item = String>) -> bool {
    locales
        .map(|locale| {
            let language = locale.split(['-', '_', '.']).next().unwrap_or_default();
            language.to_ascii_lowercase()
        })
        .find(|language| language == "fi" || language == "en")
        .is_some_and(|language| language == "fi")
}

/// The text in the current language; a text without a translation is returned as it is.
pub fn tr(text: &str) -> &str {
    translate(USE_FINNISH.load(Ordering::Relaxed), text)
}

/// [`tr`] with `%1`, `%2`, ... replaced by the arguments.
pub fn tr_args(text: &str, args: &[&str]) -> String {
    fill(tr(text), args)
}

/// A whole number with its thousands separated, such as "1,411".
pub fn number(n: u32) -> String {
    let separator = if USE_FINNISH.load(Ordering::Relaxed) {
        '\u{a0}'
    } else {
        ','
    };
    let digits = n.to_string();
    let mut text = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(separator);
        }
        text.push(digit);
    }
    text
}

/// A counted text such as `tr_n("%n track(s)", 3)`.
pub fn tr_n(text: &str, n: usize) -> String {
    translate_n(USE_FINNISH.load(Ordering::Relaxed), text, n)
}

fn translate(finnish: bool, text: &str) -> &str {
    static TABLE: LazyLock<HashMap<&str, &str>> =
        LazyLock::new(|| FINNISH.iter().copied().collect());
    match finnish {
        true => TABLE.get(text).copied().unwrap_or(text),
        false => text,
    }
}

fn translate_n(finnish: bool, text: &str, n: usize) -> String {
    let form =
        PLURALS
            .iter()
            .find(|(key, ..)| *key == text)
            .map_or(text, |(_, english, translated)| {
                let forms = if finnish { translated } else { english };
                forms[usize::from(n != 1)]
            });
    form.replace("%n", &n.to_string())
}

/// One pass, so that a "%2" inside an argument stays as it is.
fn fill(text: &str, args: &[&str]) -> String {
    let mut parts = text.split('%');
    let mut result = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let index = part.chars().next().and_then(|c| c.to_digit(10));
        match index.and_then(|i| args.get((i as usize).checked_sub(1)?)) {
            Some(arg) => result.extend([*arg, &part[1..]]),
            None => {
                let _ = write!(result, "%{part}");
            }
        }
    }
    result
}

const FINNISH: &[(&str, &str)] = &[
    (
        "%1 file next to the track",
        "%1-tiedosto kappaleen vieressä",
    ),
    ("%1 files could not be read", "%1 tiedostoa ei voitu lukea"),
    ("%1 kbps", "%1 kbps"),
    (
        "Checking whether the server can convert to MP3…",
        "Tarkistetaan, voiko palvelin muuntaa MP3-muotoon…",
    ),
    ("Choose folder…", "Valitse kansio…"),
    ("Downloading MP3…", "Ladataan MP3-tiedostoa…"),
    ("Format", "Formaatti"),
    ("MP3 (%1 kbps)", "MP3 (%1 kbps)"),
    ("MP3 saved.", "MP3-tiedosto tallennettu."),
    ("Original (%1)", "Alkuperäinen (%1)"),
    ("Original (%1, %2 kbps)", "Alkuperäinen (%1, %2 kbps)"),
    (
        "Tests with the passphrase typed above",
        "Testataan yllä kirjoitetulla tunnuslauseella",
    ),
    (
        "Tests with the password typed above",
        "Testataan yllä kirjoitetulla salasanalla",
    ),
    (
        "Tests with the saved passphrase",
        "Testataan tallennetulla tunnuslauseella",
    ),
    (
        "Tests with the saved password",
        "Testataan tallennetulla salasanalla",
    ),
    (
        "The server converts the track to MP3. The original stays unchanged.",
        "Palvelin muuntaa kappaleen MP3-muotoon. Alkuperäinen tiedosto pysyy ennallaan.",
    ),
    (
        "The server could not convert the track to MP3.",
        "Palvelin ei voinut muuntaa kappaletta MP3-muotoon.",
    ),
    (
        "The settings could not be saved",
        "Asetuksia ei voitu tallentaa",
    ),
    ("%1 tracks · %2 sources", "%1 kappaletta · %2 lähdettä"),
    (
        "%1 · Original, already small",
        "%1 · Alkuperäinen, valmiiksi pieni",
    ),
    ("%1%", "%1 %"),
    (
        "A file with this name already exists. Choose another folder.",
        "Samanniminen tiedosto on jo olemassa. Valitse toinen kansio.",
    ),
    (
        "A key is stored privately in the app.",
        "Avain on tallennettu sovelluksen yksityiseen tallennustilaan.",
    ),
    (
        "A smaller audio stream for SFTP tracks. Nothing is saved on the server. Needs ffmpeg on the server.",
        "Pienempi äänivirta SFTP-kappaleille. Palvelimelle ei tallenneta mitään. Palvelimelle on asennettava ffmpeg.",
    ),
    ("About", "Tietoja"),
    ("Add SFTP server", "Lisää SFTP-palvelin"),
    ("Add local folder", "Lisää paikallinen kansio"),
    ("Add this folder", "Lisää tämä kansio"),
    ("Add to playlist", "Lisää soittolistaan"),
    ("Add to playlist…", "Lisää soittolistaan…"),
    ("Add to queue", "Lisää jonoon"),
    (
        "Add tracks from a track, album or artist menu",
        "Lisää kappaleita kappaleen, albumin tai artistin valikosta",
    ),
    ("Album", "Albumi"),
    ("Albums", "Albumit"),
    (
        "All off by default. Your music files and sources are never uploaded; only the text named below is sent, and only when you use the feature.",
        "Kaikki oletuksena pois päältä. Musiikkitiedostojasi tai lähteitäsi ei koskaan lähetetä; vain alla mainitut tekstit lähetetään, ja vain kun käytät ominaisuutta.",
    ),
    (
        "All sources are switched off",
        "Kaikki lähteet ovat pois päältä",
    ),
    ("Alternative address", "Vaihtoehtoinen osoite"),
    ("Alternative address: %1", "Vaihtoehtoinen osoite: %1"),
    (
        "Another track is already downloading.",
        "Toisen kappaleen lataus on jo käynnissä.",
    ),
    ("Artist, album or track", "Artisti, albumi tai kappale"),
    ("Artists", "Artistit"),
    ("Automatic", "Automaattinen"),
    ("Back", "Takaisin"),
    (
        "Balanced · 96 kbps · about 43 MB/h",
        "Tasapainoinen · 96 kbps · noin 43 Mt/h",
    ),
    ("Bass", "Basso"),
    ("Buffering… %1 %", "Puskuroidaan… %1 %"),
    ("Can't play this file", "Tiedostoa ei voi toistaa"),
    ("Cancel", "Peruuta"),
    ("Cancel download", "Peru lataus"),
    ("Canceling…", "Perutaan…"),
    ("Cancelled", "Peruttu"),
    (
        "Cannot list the music folder: %1",
        "Musiikkikansion sisältöä ei voi lukea: %1",
    ),
    ("Cannot open SFTP: %1", "SFTP-yhteyttä ei voi avata: %1"),
    ("Cannot store the key", "Avainta ei voi tallentaa"),
    ("Checking…", "Tarkistetaan…"),
    (
        "Choose New playlist to create one",
        "Luo valitsemalla Uusi soittolista",
    ),
    (
        "Choose a folder with music.",
        "Valitse kansio, jossa on musiikkia.",
    ),
    (
        "Choose a writable download folder.",
        "Valitse kansio, johon voi tallentaa tiedostoja.",
    ),
    ("Choose another folder", "Valitse toinen kansio"),
    ("Choose download folder", "Valitse tallennuskansio"),
    ("Choose location", "Valitse sijainti"),
    ("Choose private key", "Valitse yksityinen avain"),
    ("Clear queue", "Tyhjennä jono"),
    ("Clear search", "Tyhjennä haku"),
    ("Clearing queue", "Tyhjennetään jonoa"),
    ("Close", "Sulje"),
    (
        "Connected, but the music folder was not found.",
        "Yhteys toimii, mutta musiikkikansiota ei löytynyt.",
    ),
    (
        "Connected. Music folder found.",
        "Yhteys toimii. Musiikkikansio löytyi.",
    ),
    (
        "Connected. Music folder found. Server scan: %1.",
        "Yhteys toimii. Musiikkikansio löytyi. Palvelinskannaus: %1.",
    ),
    ("Connecting…", "Yhdistetään…"),
    ("Connection failed: %1", "Yhteys epäonnistui: %1"),
    (
        "Connection lost during server scan",
        "Yhteys katkesi palvelinskannauksen aikana",
    ),
    (
        "Could not add the tracks. Try again.",
        "Kappaleita ei voitu lisätä. Yritä uudelleen.",
    ),
    ("Could not check (%1)", "Tarkistus ei onnistunut (%1)"),
    (
        "Could not create the folder %1",
        "Kansiota %1 ei voitu luoda",
    ),
    (
        "Could not read the original track.",
        "Alkuperäistä tiedostoa ei voitu lukea.",
    ),
    (
        "Could not save the track in this folder.",
        "Kappaletta ei voitu tallentaa tähän kansioon.",
    ),
    ("Could not write the file", "Tiedostoa ei voitu kirjoittaa"),
    ("Cover art", "Kansikuva"),
    ("Cover art lookup", "Kansikuvien haku"),
    ("Create the first one above", "Luo ensimmäinen yläpuolelta"),
    ("Data saver", "Datansäästö"),
    ("Data saver available", "Datansäästö käytettävissä"),
    (
        "Data saver is not available on %1",
        "Datansäästö ei ole käytettävissä palvelimella %1",
    ),
    ("Data saver per server", "Datansäästö palvelimittain"),
    ("Data saver sound quality", "Datansäästön äänenlaatu"),
    ("Delete playlist", "Poista soittolista"),
    ("Deleting playlist", "Poistetaan soittolistaa"),
    ("Documents", "Asiakirjat"),
    ("Done", "Valmis"),
    ("Download", "Lataa"),
    ("Download canceled.", "Lataus peruttu."),
    ("Downloading original…", "Ladataan alkuperäistä tiedostoa…"),
    ("Downloads", "Lataukset"),
    ("Drag to reorder", "Siirrä kappaletta"),
    (
        "Drop folders here to add them",
        "Lisää kansiot pudottamalla ne tähän",
    ),
    ("Edit SFTP server", "Muokkaa SFTP-palvelinta"),
    ("Enter a host name", "Anna palvelimen nimi"),
    ("Enter a user name", "Anna käyttäjätunnus"),
    (
        "Enter a valid port number first.",
        "Anna ensin kelvollinen porttinumero.",
    ),
    (
        "Enter the alternative address as a host name or address, optionally followed by :port",
        "Anna vaihtoehtoinen osoite palvelimen nimenä tai IP-osoitteena, halutessasi muodossa osoite:portti",
    ),
    (
        "Enter the remote music folder",
        "Anna palvelimen musiikkikansio",
    ),
    ("Error: %1", "Virhe: %1"),
    ("Export as M3U8", "Vie M3U8-tiedostoksi"),
    ("Export failed: %1", "Vienti epäonnistui: %1"),
    ("Exported to %1", "Viety: %1"),
    ("File tags", "Tiedoston tagit"),
    ("Find guitar or bass tabs…", "Etsi kitara- tai bassotabit…"),
    ("Find tabs", "Etsi tabit"),
    ("Go to album", "Siirry albumiin"),
    ("Guitar", "Kitara"),
    ("Hide", "Piilota"),
    ("Hide duplicates", "Piilota kaksoiskappaleet"),
    (
        "High · 128 kbps · about 58 MB/h",
        "Korkea · 128 kbps · noin 58 Mt/h",
    ),
    ("Host", "Palvelin"),
    ("Host key fingerprint:", "Isäntäavaimen sormenjälki:"),
    (
        "Import a private key file",
        "Tuo yksityisen avaimen tiedosto",
    ),
    ("Import private key…", "Tuo yksityinen avain…"),
    ("Instrument", "Soitin"),
    ("Invalid source", "Virheellinen lähde"),
    ("Key import failed: %1", "Avaimen tuonti epäonnistui: %1"),
    (
        "Key imported into private storage.",
        "Avain tuotiin yksityiseen tallennustilaan.",
    ),
    (
        "Key passphrase (optional)",
        "Avaimen tunnuslause (valinnainen)",
    ),
    (
        "Key the alternative address presents:",
        "Vaihtoehtoisen osoitteen tarjoama avain:",
    ),
    (
        "Key the server presents now:",
        "Palvelimen nyt tarjoama avain:",
    ),
    ("Language", "Kieli"),
    ("Library", "Kirjasto"),
    ("License: %1", "Lisenssi: %1"),
    (
        "Listing folders (%1), %2 music files",
        "Käydään läpi kansioita (%1), %2 musiikkitiedostoa",
    ),
    ("Local", "Paikallinen"),
    (
        "Local copies always win over SFTP copies. Otherwise, prefer lossless audio, then higher bitrate, then higher sample rate.",
        "Paikallinen kopio voittaa aina SFTP-kopion. Muuten etusijalla on häviötön ääni, sitten suurempi bittinopeus ja sitten suurempi näytteenottotaajuus.",
    ),
    ("Local folders", "Paikalliset kansiot"),
    (
        "Looked in the file tags and next to the file. Online lookup is off in Settings.",
        "Etsittiin tiedoston tageista ja sen vierestä. Haku verkosta on pois päältä asetuksissa.",
    ),
    (
        "Low · 64 kbps · about 29 MB/h",
        "Matala · 64 kbps · noin 29 Mt/h",
    ),
    ("Lyrics", "Sanat"),
    ("Main address: %1", "Pääosoite: %1"),
    (
        "Maximum · 320 kbps · about 144 MB/h",
        "Maksimi · 320 kbps · noin 144 Mt/h",
    ),
    ("Menu of %1", "Valikko: %1"),
    ("Mini player", "Minisoitin"),
    ("More actions", "Lisää toimintoja"),
    ("Move down", "Siirrä alas"),
    ("Move up", "Siirrä ylös"),
    ("Music", "Musiikki"),
    ("Mute", "Mykistä"),
    ("Name", "Nimi"),
    (
        "Never run commands on the server; read tags over SFTP.",
        "Älä koskaan suorita komentoja palvelimella; lue tagit SFTP:n kautta.",
    ),
    ("New playlist", "Uusi soittolista"),
    ("New playlist…", "Uusi soittolista…"),
    ("Next", "Seuraava"),
    ("No SFTP servers yet.", "Ei vielä SFTP-palvelimia."),
    (
        "No accessible download folders",
        "Ei käytettävissä olevia tallennuskansioita",
    ),
    (
        "No accessible music locations",
        "Ei käytettävissä olevia musiikkisijainteja",
    ),
    ("No albums", "Ei albumeita"),
    (
        "No changes since last scan",
        "Ei muutoksia edellisen skannauksen jälkeen",
    ),
    ("No local folders yet.", "Ei vielä paikallisia kansioita."),
    ("No lyrics found", "Sanoja ei löytynyt"),
    ("No music sources yet", "Ei vielä musiikkilähteitä"),
    ("No music yet", "Ei vielä musiikkia"),
    ("No playlists yet", "Ei vielä soittolistoja"),
    (
        "No servers yet. Choose Add SFTP server to add one.",
        "Ei vielä palvelimia. Lisää valitsemalla Lisää SFTP-palvelin.",
    ),
    ("No subfolders", "Ei alikansioita"),
    (
        "No supported music files found",
        "Tuettuja musiikkitiedostoja ei löytynyt",
    ),
    ("Not available (%1)", "Ei käytettävissä (%1)"),
    (
        "Not checked yet · click to check",
        "Ei vielä tarkistettu · tarkista napsauttamalla",
    ),
    ("Not in the library", "Ei kirjastossa"),
    ("Not scanned yet", "Ei vielä skannattu"),
    (
        "Nothing embedded, no .lrc or .txt next to the file, and nothing online",
        "Ei tiedostoon upotettuja sanoja, ei .lrc- tai .txt-tiedostoa vieressä eikä mitään verkosta",
    ),
    ("Nothing matches", "Ei osumia"),
    ("Now playing", "Nyt soi"),
    ("Now playing shows", "Nyt soi -näkymässä"),
    ("Online features", "Verkko-ominaisuudet"),
    ("Online lyrics", "Sanat verkosta"),
    ("Open", "Avaa"),
    (
        "Open Sources to add music",
        "Lisää musiikkia avaamalla Lähteet",
    ),
    ("Open the main window", "Avaa pääikkuna"),
    ("Opus %1 kbps · Data saver", "Opus %1 kbps · Datansäästö"),
    ("Original", "Alkuperäinen"),
    (
        "Original track saved.",
        "Alkuperäinen tiedosto tallennettu.",
    ),
    ("Password", "Salasana"),
    ("Pause", "Tauko"),
    (
        "Pick a key file. It is copied into the app's private storage.",
        "Valitse avaintiedosto. Se kopioidaan sovelluksen yksityiseen tallennustilaan.",
    ),
    ("Play", "Toista"),
    ("Play album", "Toista albumi"),
    ("Play all", "Toista kaikki"),
    ("Play next", "Toista seuraavaksi"),
    ("Play original", "Toista alkuperäinen"),
    ("Play playlist", "Toista soittolista"),
    (
        "Play the original file instead? It uses more data. Shellbeat will not ask again for this server until it is restarted.",
        "Toistetaanko alkuperäinen tiedosto? Se kuluttaa enemmän dataa. Shellbeat ei kysy tätä uudelleen tästä palvelimesta ennen kuin sovellus käynnistetään uudelleen.",
    ),
    ("Playback preferences", "Toistoasetukset"),
    ("Playlist name", "Soittolistan nimi"),
    ("Playlist not found", "Soittolistaa ei löydy"),
    ("Playlists", "Soittolistat"),
    ("Port", "Portti"),
    ("Position", "Kohta"),
    ("Previous", "Edellinen"),
    ("Private key", "Yksityinen avain"),
    ("Quality", "Laatu"),
    ("Queue", "Jono"),
    ("Remote music folder", "Musiikkikansio palvelimella"),
    ("Remove", "Poista"),
    ("Remove server", "Poista palvelin"),
    (
        "Remove the saved passphrase",
        "Poista tallennettu tunnuslause",
    ),
    ("Removing", "Poistetaan"),
    ("Removing server", "Poistetaan palvelinta"),
    ("Rename", "Nimeä uudelleen"),
    ("Rename playlist", "Nimeä soittolista uudelleen"),
    ("Repeat", "Toista uudelleen"),
    ("Repeat all", "Toista kaikki uudelleen"),
    ("Repeat one", "Toista yksi uudelleen"),
    ("Replace private key…", "Vaihda yksityinen avain…"),
    (
        "Replace the trusted key only if you know why it changed, for example the server was reinstalled. Check the new fingerprint with the server's owner first.",
        "Korvaa luotettu avain vain, jos tiedät miksi se muuttui, esimerkiksi palvelin asennettiin uudelleen. Tarkista uusi sormenjälki ensin palvelimen ylläpitäjältä.",
    ),
    ("Replace trusted key", "Korvaa luotettu avain"),
    ("Replacing trusted key", "Korvataan luotettua avainta"),
    ("Rescan sources", "Skannaa lähteet uudelleen"),
    ("SFTP", "SFTP"),
    (
        "SFTP fallback (partial reads)",
        "SFTP-varatapa (osittaiset luvut)",
    ),
    (
        "SFTP fallback: %1 of %2 files",
        "SFTP-varatapa: %1/%2 tiedostoa",
    ),
    ("SFTP only", "Vain SFTP"),
    ("SFTP servers", "SFTP-palvelimet"),
    ("Save", "Tallenna"),
    ("Save as playlist…", "Tallenna soittolistaksi…"),
    ("Save here", "Tallenna tähän"),
    (
        "Saved (leave empty to keep)",
        "Tallennettu (jätä tyhjäksi, niin se säilyy)",
    ),
    ("Scan all sources", "Skannaa kaikki lähteet"),
    ("Scan mode", "Skannaustapa"),
    ("Scanning sources…", "Skannataan lähteitä…"),
    ("Search for", "Hakusanat"),
    ("Select multiple", "Valitse useita"),
    ("Selected: %1", "Valittu: %1"),
    (
        "Sends artist and album names to MusicBrainz and the Cover Art Archive for albums without a cover.",
        "Lähettää artistin ja albumin nimen MusicBrainziin ja Cover Art Archiveen albumeista, joilla ei ole kansikuvaa.",
    ),
    (
        "Sends title, artist, album and length to LRCLIB when a track has no embedded or sidecar lyrics.",
        "Lähettää kappaleen nimen, artistin, albumin ja keston LRCLIBiin, kun kappaleella ei ole upotettuja sanoja eikä sanatiedostoa vieressä.",
    ),
    ("Server scan (ffprobe)", "Palvelinskannaus (ffprobe)"),
    (
        "Server scan + SFTP fallback",
        "Palvelinskannaus + SFTP-varatapa",
    ),
    (
        "Server scan: %1 of %2 files",
        "Palvelinskannaus: %1/%2 tiedostoa",
    ),
    ("Settings", "Asetukset"),
    ("Show as a grid", "Näytä ruudukkona"),
    ("Show cover", "Näytä kansikuva"),
    ("Show lyrics", "Näytä sanat"),
    ("Show queue", "Näytä jono"),
    (
        "Shows “Find guitar or bass tabs” on Now playing. It opens Songsterr in the browser with the artist and title.",
        "Näyttää Nyt soi -näkymässä toiminnon ”Etsi kitara- tai bassotabit”. Se avaa Songsterrin selaimessa artistin ja kappaleen nimellä.",
    ),
    ("Shuffle", "Sekoita"),
    ("Shuffle album", "Sekoita albumi"),
    ("Shuffle all", "Sekoita kaikki"),
    ("Shuffle playlist", "Sekoita soittolista"),
    ("Sign in with", "Kirjautumistapa"),
    ("Source: %1", "Lähde: %1"),
    ("Sources", "Lähteet"),
    ("Streaming quality", "Suoratoiston laatu"),
    (
        "Subfolders are included when scanning.",
        "Alikansiot skannataan mukaan.",
    ),
    ("Switched off", "Pois päältä"),
    ("System language", "Järjestelmän kieli"),
    ("Tab search", "Tabulatuurihaku"),
    ("Test connection", "Testaa yhteys"),
    ("Testing…", "Testataan…"),
    (
        "The alternative address is only used when it presents the same key as the main address. If this is the same server, fix the key on the main address first; otherwise check the address.",
        "Vaihtoehtoista osoitetta käytetään vain, jos se tarjoaa saman avaimen kuin pääosoite. Jos kyseessä on sama palvelin, korjaa ensin pääosoitteen avain. Muussa tapauksessa tarkista osoite.",
    ),
    (
        "The alternative address presents a different host key than the main address. It was not used.",
        "Vaihtoehtoinen osoite tarjoaa eri isäntäavaimen kuin pääosoite. Sitä ei käytetty.",
    ),
    ("The file cannot be read", "Tiedostoa ei voi lukea"),
    (
        "No password is saved for this server",
        "Tälle palvelimelle ei ole tallennettu salasanaa",
    ),
    (
        "This key needs an SSH agent, but none is running",
        "Tämä avain tarvitsee SSH-agentin, mutta sellainen ei ole käynnissä",
    ),
    (
        "The SSH agent does not hold this key",
        "SSH-agentilla ei ole tätä avainta",
    ),
    (
        "The SSH agent refused to use this key",
        "SSH-agentti kieltäytyi käyttämästä tätä avainta",
    ),
    (
        "The server or the SSH agent stopped answering",
        "Palvelin tai SSH-agentti lakkasi vastaamasta",
    ),
    (
        "The file is not a PEM, OpenSSH or PuTTY key",
        "Tiedosto ei ole PEM-, OpenSSH- tai PuTTY-muotoinen avain",
    ),
    (
        "The file is too large to be a private key",
        "Tiedosto on liian suuri yksityiseksi avaimeksi",
    ),
    (
        "The playlist could not be saved",
        "Soittolistaa ei voitu tallentaa",
    ),
    (
        "The port must be between 1 and 65535",
        "Portin on oltava välillä 1–65535",
    ),
    ("The queue is empty", "Jono on tyhjä"),
    (
        "The server's host key is not known yet.",
        "Palvelimen isäntäavain ei ole vielä tiedossa.",
    ),
    (
        "The server's host key is not trusted yet. Test the connection to review it.",
        "Palvelimen isäntäavaimeen ei vielä luoteta. Tarkista se testaamalla yhteys.",
    ),
    (
        "The system keychain could not be used",
        "Järjestelmän avainnippua ei voitu käyttää",
    ),
    ("Third-party notices", "Kolmansien osapuolten lisenssit"),
    (
        "This folder could not be added.",
        "Tätä kansiota ei voitu lisätä.",
    ),
    (
        "This opens %1 in the browser and sends it the text “%2”. Nothing else leaves the computer.",
        "Tämä avaa palvelun %1 selaimessa ja lähettää sille tekstin ”%2”. Mitään muuta ei lähetetä tietokoneelta.",
    ),
    ("This playlist is empty", "Soittolista on tyhjä"),
    (
        "This server cannot convert this track to MP3.",
        "Tämä palvelin ei voi muuntaa tätä kappaletta MP3-muotoon.",
    ),
    (
        "This track has an invalid filename.",
        "Kappaleen tiedostonimi ei kelpaa.",
    ),
    (
        "This track is no longer available.",
        "Kappale ei ole enää käytettävissä.",
    ),
    ("Track download status", "Latauksen tila"),
    ("Track menu", "Kappaleen valikko"),
    (
        "Trust the host key of the main address first. The alternative address is only used when it presents the same key.",
        "Luota ensin pääosoitteen isäntäavaimeen. Vaihtoehtoista osoitetta käytetään vain, jos se tarjoaa saman avaimen.",
    ),
    ("Trust this host key", "Luota tähän isäntäavaimeen"),
    (
        "Trusted key of the main address:",
        "Pääosoitteen luotettu avain:",
    ),
    ("Trusted key:", "Luotettu avain:"),
    ("Unavailable", "Ei käytettävissä"),
    ("Unavailable folders: %1", "Kansiot eivät käytettävissä: %1"),
    ("Undo", "Kumoa"),
    ("Unknown album", "Tuntematon albumi"),
    ("Unknown artist", "Tuntematon artisti"),
    ("Unmute", "Poista mykistys"),
    ("Up one level", "Ylempään kansioon"),
    ("Updating library…", "Päivitetään kirjastoa…"),
    (
        "Use Play next or Add to queue from a track, album or artist",
        "Valitse kappaleen, albumin tai artistin valikosta Toista seuraavaksi tai Lisää jonoon",
    ),
    (
        "Use ffprobe on the server when available, otherwise read tags over SFTP.",
        "Käytä palvelimen ffprobea, jos se on saatavilla, muuten lue tagit SFTP:n kautta.",
    ),
    (
        "Used when the main address can't be reached, for example over a VPN.",
        "Esimerkiksi VPN-osoite. Käytetään, kun pääosoitteeseen ei saada yhteyttä.",
    ),
    ("User name", "Käyttäjätunnus"),
    ("Version %1", "Versio %1"),
    (
        "Very high · 256 kbps · about 115 MB/h",
        "Erittäin korkea · 256 kbps · noin 115 Mt/h",
    ),
    ("Volume", "Äänenvoimakkuus"),
    (
        "WARNING: the alternative address (%1) presents a different host key than the main address. It will not be used.",
        "VAROITUS: vaihtoehtoinen osoite (%1) tarjoaa eri isäntäavaimen kuin pääosoite. Sitä ei käytetä.",
    ),
    (
        "WARNING: the host key of this server has CHANGED. Someone may be intercepting the connection. Nothing was sent.",
        "VAROITUS: tämän palvelimen isäntäavain on MUUTTUNUT. Joku voi kaapata yhteyden. Mitään ei lähetetty.",
    ),
    (
        "WARNING: the main address (%1) presented a changed host key. Connected through the trusted alternative address.",
        "VAROITUS: pääosoite (%1) tarjosi muuttuneen isäntäavaimen. Yhteys muodostettiin luotetun vaihtoehtoisen osoitteen kautta.",
    ),
    (
        "WARNING: the server's host key has changed. Scanning was stopped.",
        "VAROITUS: palvelimen isäntäavain on muuttunut. Skannaus keskeytettiin.",
    ),
    (
        "Wait for the scan to finish",
        "Odota, että skannaus valmistuu",
    ),
    ("Waiting to scan…", "Odottaa skannausta…"),
    (
        "cannot connect to the server",
        "palvelimeen ei saada yhteyttä",
    ),
    ("ffmpeg failed, status %1", "ffmpeg epäonnistui, tila %1"),
    (
        "ffmpeg has no MP3 encoder",
        "ffmpegissä ei ole MP3-kooderia",
    ),
    (
        "ffmpeg has no Opus encoder",
        "ffmpegissä ei ole Opus-kooderia",
    ),
    ("ffmpeg not found", "ffmpegiä ei löydy"),
    ("ffprobe available", "ffprobe käytettävissä"),
    ("matching “%1”", "haulla ”%1”"),
    (
        "not available, SFTP fallback will be used",
        "ei käytettävissä, käytetään SFTP-varatapaa",
    ),
    (
        "the server does not allow running commands: %1",
        "palvelin ei salli komentojen suorittamista: %1",
    ),
];

/// Key, then one and many in English and in Finnish.
const PLURALS: &[(&str, [&str; 2], [&str; 2])] = &[
    (
        "%n track(s)",
        ["%n track", "%n tracks"],
        ["%n kappale", "%n kappaletta"],
    ),
    (
        "%n album(s)",
        ["%n album", "%n albums"],
        ["%n albumi", "%n albumia"],
    ),
    (
        "%n artist(s)",
        ["%n artist", "%n artists"],
        ["%n artisti", "%n artistia"],
    ),
    (
        "%n playlist(s)",
        ["%n playlist", "%n playlists"],
        ["%n soittolista", "%n soittolistaa"],
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn placeholders(text: &str) -> HashSet<&str> {
        text.match_indices('%')
            .filter_map(|(i, _)| text.get(i..i + 2))
            .filter(|p| p.ends_with(|c: char| c.is_ascii_digit() || c == 'n'))
            .collect()
    }

    #[test]
    fn the_table_is_complete() {
        let mut keys = HashSet::new();
        for (english, finnish) in FINNISH {
            assert!(keys.insert(english), "twice: {english}");
            assert!(!finnish.is_empty(), "{english}");
            assert_eq!(placeholders(english), placeholders(finnish), "{english}");
        }
        for (_, english, finnish) in PLURALS {
            for form in english.iter().chain(finnish) {
                assert!(form.contains("%n"), "{form}");
            }
        }
    }

    #[test]
    fn no_phone_words() {
        let words = [
            "sailfish",
            "pull down",
            "pull-down",
            "long-press",
            "phone",
            "tap ",
            "memory card",
            "vetämällä",
            "vedä ",
            "napauttamalla",
            "puhelin",
            "muistikort",
            "device",
            "laitteelta",
        ];
        for text in FINNISH
            .iter()
            .flat_map(|(english, finnish)| [english, finnish])
        {
            let lower = text.to_lowercase();
            assert!(!words.iter().any(|word| lower.contains(word)), "{text}");
        }
    }

    #[test]
    fn translations() {
        assert_eq!(translate(true, "Now playing"), "Nyt soi");
        assert_eq!(translate(false, "Now playing"), "Now playing");
        assert_eq!(translate(true, "Not a known text"), "Not a known text");
        assert_eq!(translate_n(false, "%n track(s)", 1), "1 track");
        assert_eq!(translate_n(false, "%n track(s)", 0), "0 tracks");
        assert_eq!(translate_n(true, "%n track(s)", 1), "1 kappale");
        assert_eq!(translate_n(true, "%n track(s)", 12), "12 kappaletta");
        assert_eq!(number(0), "0");
        assert_eq!(number(191), "191");
        assert_eq!(number(1_411_000), "1,411,000");
    }

    #[test]
    fn arguments() {
        assert_eq!(fill("%1 of %2", &["%2", "é"]), "%2 of é");
        assert_eq!(fill("%1%", &["5"]), "5%");
        assert_eq!(fill("%1 %", &["5"]), "5 %");
        assert_eq!(fill("%3 %0 %ä", &["5"]), "%3 %0 %ä");
    }

    #[test]
    fn system_language() {
        let prefers = |list: &[&str]| prefers_finnish(list.iter().map(|l| l.to_string()));
        assert!(prefers(&["fi-FI"]) && prefers(&["sv-SE", "fi_FI.UTF-8", "en-US"]));
        assert!(!prefers(&["en-FI", "fi-FI"]) && !prefers(&["fil-PH"]) && !prefers(&[]));
    }
}
