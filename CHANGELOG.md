# Changelog / Historia zmian

## 0.1.29

### Added
- XMLTV can only fill the gaps in the broadcast EPG (Settings › EPG & icons). On for new installations; existing ones keep XMLTV in first place until it is switched. A change of sources or of this setting starts an import at once.

### Fixed
- XMLTV import of large public guides (tens of MB, hundreds of channels) keeps only the programmes of matched channels in memory and no longer runs on the threads that serve streams.
- With XMLTV in first place, a broadcast programme with a slightly different start no longer appears next to the XMLTV one.
- XMLTV programmes that run a minute or two into the next one no longer delete each other.
- A description is not carried over to another programme that takes the same place.

### Dodano
- XMLTV może tylko uzupełniać braki w EPG z anteny (Ustawienia › EPG i ikony). Włączone w nowych instalacjach; w istniejących XMLTV ma pierwszeństwo, dopóki tego nie zmienisz. Zmiana źródeł lub tej opcji od razu uruchamia import.

### Poprawki
- Import dużych publicznych EPG w XMLTV (dziesiątki MB, setki kanałów) trzyma w pamięci tylko audycje dopasowanych kanałów i nie działa już na wątkach obsługujących strumienie.
- Gdy XMLTV ma pierwszeństwo, audycja z anteny o nieco innym początku nie pojawia się już obok tej z XMLTV.
- Audycje z XMLTV zachodzące o minutę–dwie na następną już się wzajemnie nie kasują.
- Opis nie przechodzi na inną audycję, która zajęła to samo miejsce.

## 0.1.28

### Security
- The ffmpeg path set in the panel must point to a program called `ffmpeg…`, and the H.264 arguments may only contain encoder options (plus devices under `/dev/dri`): a panel administrator can no longer start another program or open other files and addresses.
- SQLite updated to 3.54 (CVE-2026-119375) with `sqlx` 0.9; the unmaintained `chrono` replaced with `jiff`. Building needs Rust 1.94.

### Added
- Channels: entries whose service was not on their multiplex in the last scan are marked “missing from the mux”, with a filter. Nothing is deleted automatically.

### Fixed
- Stopping, restarting or upgrading the service no longer waits for open streams and TV connections (up to 90 s); they are closed after 3 seconds.

### Bezpieczeństwo
- Ścieżka ffmpeg ustawiana w panelu musi wskazywać program o nazwie `ffmpeg…`, a argumenty H.264 mogą zawierać tylko opcje kodowania (oraz urządzenia z `/dev/dri`): administrator panelu nie uruchomi już innego programu ani nie otworzy innych plików i adresów.
- SQLite zaktualizowany do 3.54 (CVE-2026-119375) razem z `sqlx` 0.9; nierozwijane `chrono` zastąpione przez `jiff`. Budowanie wymaga Rusta 1.94.

### Dodano
- Kanały: wpisy, których usługi nie było na ich multipleksie w ostatnim skanie, są oznaczone „nieobecny na muxie”; jest też filtr. Nic nie jest usuwane automatycznie.

### Poprawki
- Zatrzymanie, restart i aktualizacja usługi nie czekają już na otwarte strumienie i połączenia TV (do 90 s); są zamykane po 3 sekundach.

## 0.1.27

### Fixed
- Scan (also the daily background one): data left in the DVR buffer by the previous multiplex is dropped on every retune. It could be read as the next frequency, which gave that multiplex a foreign TSID (its channels stopped getting EPG until a later correct scan) and created duplicate channels. A result identical to the previous frequency is now read again before it is stored.
- OTA EPG: no more holes on multiplexes whose EIT is re-generated (e.g. DVB-T on cable). Neighbouring events that overlap by a minute or two no longer delete each other; only an event that overlaps another by more than half replaces it. A weaker EIT table (present/following, another multiplex) only fills gaps and never deletes or overwrites the multiplex's own schedule.
- VLC buttons (TV, channel list, player) and `/playlist.m3u` for a signed-in panel user: stream links carry a temporary playback ticket (valid 24 h, watching only), so VLC plays at once without a token. Public channel links keep their `share=` code in the VLC playlist.

### Security
- Panel viewers could read the configuration backup, access tokens, TV user passwords (`/api/tokens`, `/api/backup`, `/api/links`), accounts and logs. These are for administrators only now; for viewers, XMLTV source addresses are shortened to the host.
- HTSP: a deeply nested message sent before signing in could overflow the stack and stop the server. Nesting, the size of messages before sign-in and the number of open files are limited.
- Another website opened in a browser on the open local network could schedule or delete recordings through the tvheadend API. Such requests are refused; TV apps are not affected.
- The failed-login limit now also covers TV users (HTTP Basic and HTSP).
- Logs no longer contain public link codes and pairing secrets; line breaks in requests cannot forge log lines.
- Channel icons (SVG) and all HTML pages are sent with a Content-Security-Policy. XMLTV and icon downloads are limited while downloading and unpacking.
- Updated `serde_json`, `quick-xml` and `url` (published advisories).
- Recordings from TV apps: at most 12 h, padding at most 3 h, like in the panel.

### Changed
- Panel: scripts and styles are sent compressed (prepared at build time); the guide (XMLTV) and API answers are compressed when the client supports it.
- Less database work: the overview no longer loads all services and recordings every 2 s, and a panel request takes the write lock at most once a minute.
- HTTP Basic: a verified panel password is remembered for 5 minutes instead of being hashed with every HLS segment; hashing no longer blocks streams.
- Panel: refreshes do not pile up on a slow link, the TV guide uses one click handler instead of thousands.
- HTSP: a failed database read no longer clears the whole guide on the client.
- HLS opened with a playback ticket (VLC) also gets its segments.

### Poprawki
- Skanowanie (także codzienne w tle): przy każdym przestrojeniu odrzucane są dane poprzedniego multipleksu pozostałe w buforze DVR. Mogły zostać odczytane jako następna częstotliwość, przez co multipleks dostawał cudzy TSID (jego kanały traciły EPG do kolejnego poprawnego skanu) i powstawały zdublowane kanały. Wynik identyczny z poprzednią częstotliwością jest przed zapisem odczytywany ponownie.
- EPG z anteny: koniec z dziurami na multipleksach z przepisywanym EIT (np. DVB-T w kablówce). Sąsiednie audycje zachodzące na siebie o minutę–dwie już się wzajemnie nie kasują; audycję zastępuje tylko taka, która pokrywa ją w ponad połowie. Słabsza tablica EIT (teraz/następny, inny multipleks) tylko uzupełnia luki i nie kasuje ani nie nadpisuje własnego harmonogramu multipleksu.
- Przyciski VLC (TV, lista kanałów, odtwarzacz) i `/playlist.m3u` dla zalogowanego użytkownika panelu: linki strumieni zawierają tymczasowy bilet odtwarzania (ważny 24 h, tylko oglądanie), więc VLC odtwarza od razu, bez tokenu. Publiczne linki kanału zachowują kod `share=` w playliście VLC.

### Bezpieczeństwo
- Konto z rolą „viewer” mogło odczytać kopię konfiguracji, tokeny, hasła użytkowników TV (`/api/tokens`, `/api/backup`, `/api/links`), konta i logi. Teraz są tylko dla administratorów; adresy źródeł XMLTV viewer widzi skrócone do hosta.
- HTSP: głęboko zagnieżdżona wiadomość wysłana przed zalogowaniem mogła przepełnić stos i zatrzymać serwer. Ograniczono zagnieżdżenie, rozmiar wiadomości przed logowaniem i liczbę otwartych plików.
- Obca strona otwarta w przeglądarce w otwartej sieci lokalnej mogła zlecać i usuwać nagrania przez API tvheadend. Takie żądania są odrzucane; aplikacji TV to nie dotyczy.
- Limit nieudanych logowań obejmuje też użytkowników TV (HTTP Basic i HTSP).
- Logi nie zawierają już kodów linków publicznych ani sekretów parowania; znaki końca linii w żądaniu nie podrobią wpisu.
- Ikony kanałów (SVG) i wszystkie strony HTML mają Content-Security-Policy. Pobieranie XMLTV i ikon jest ograniczane już w trakcie pobierania i rozpakowywania.
- Zaktualizowano `serde_json`, `quick-xml` i `url` (opublikowane podatności).
- Nagrania z aplikacji TV: najwyżej 12 h, marginesy najwyżej 3 h, jak w panelu.

### Zmiany
- Panel: skrypty i style są wysyłane skompresowane (przygotowane przy budowaniu); EPG (XMLTV) i odpowiedzi API są kompresowane, gdy klient to obsługuje.
- Mniej pracy bazy: Przegląd nie wczytuje już co 2 s wszystkich serwisów i nagrań, a żądania panelu zajmują blokadę zapisu najwyżej raz na minutę.
- HTTP Basic: sprawdzone hasło panelu jest pamiętane 5 minut zamiast liczenia skrótu przy każdym segmencie HLS; liczenie skrótu nie wstrzymuje strumieni.
- Panel: odświeżanie nie kumuluje zapytań na wolnym łączu, siatka EPG ma jedną obsługę kliknięć zamiast tysięcy.
- HTSP: nieudany odczyt bazy nie czyści już całego EPG w kliencie.
- HLS otwarty z biletem odtwarzania (VLC) dostaje też segmenty.

## 0.1.26

### Changed
- Recordings and Logs: use the same full-width horizontal navigation above the content panels as Access and Settings; retain log counters and horizontal scroll position during updates.
- Settings: grouped horizontal tab navigation consistent with other panel pages, clearer form sections, full-width forms and horizontal scrolling on narrow screens.
- Overview: plot the 1-, 5- and 15-minute system load averages with current values and hover details.

### Zmiany
- Nagrania i Logi: takie samo poziome menu na pełną szerokość nad panelami jak w Dostępie i Ustawieniach; zachowane liczniki logów i pozycja przewijania menu podczas odświeżania.
- Ustawienia: pogrupowane poziome zakładki zgodne z resztą panelu, czytelniejsze sekcje formularzy, pełna szerokość formularzy i przewijanie menu na wąskich ekranach.
- Przegląd: wykres średniego obciążenia systemu z 1, 5 i 15 minut z bieżącymi wartościami i szczegółami po najechaniu.

## 0.1.25

### Fixed
- OTA EPG: collect due multiplexes consecutively and release unused tuners immediately after each grab.
- Record EPG freshness only after the collection window and successful storage of actual-mux schedule data. Retry empty, failed or interrupted grabs.
- Keep passive EIT collection and give viewing and recording priority.
- New installations default to a 3-hour refresh interval and 90 seconds per mux. Existing settings are preserved.

### Poprawki
- EPG OTA: kolejne pobieranie z MUX-ów wymagających odświeżenia i natychmiastowe zwalnianie nieużywanych tunerów.
- Zapis daty odświeżenia dopiero po zakończeniu okna pobierania i udanym zapisie harmonogramu EIT danego MUX-a. Ponawianie pustych, nieudanych lub przerwanych pobrań.
- Zachowanie pasywnego zbierania EIT i pierwszeństwa oglądania oraz nagrywania.
- Domyślnie co 3 godziny i 90 sekund na MUX w nowych instalacjach. Dotychczasowe ustawienia pozostają bez zmian.
