# Changelog / Historia zmian

## Unreleased

### Fixed
- OTA EPG: no more holes on multiplexes whose EIT is re-generated (e.g. DVB-T on cable). Neighbouring events that overlap by a minute or two no longer delete each other; only an event that overlaps another by more than half replaces it. A weaker EIT table (present/following, another multiplex) only fills gaps and never deletes or overwrites the multiplex's own schedule.
- VLC buttons (TV, channel list, player) and `/playlist.m3u` for a signed-in panel user: stream links carry a temporary playback ticket (valid 24 h, watching only), so VLC plays at once without a token. Public channel links keep their `share=` code in the VLC playlist.

### Poprawki
- EPG z anteny: koniec z dziurami na multipleksach z przepisywanym EIT (np. DVB-T w kablówce). Sąsiednie audycje zachodzące na siebie o minutę–dwie już się wzajemnie nie kasują; audycję zastępuje tylko taka, która pokrywa ją w ponad połowie. Słabsza tablica EIT (teraz/następny, inny multipleks) tylko uzupełnia luki i nie kasuje ani nie nadpisuje własnego harmonogramu multipleksu.
- Przyciski VLC (TV, lista kanałów, odtwarzacz) i `/playlist.m3u` dla zalogowanego użytkownika panelu: linki strumieni zawierają tymczasowy bilet odtwarzania (ważny 24 h, tylko oglądanie), więc VLC odtwarza od razu, bez tokenu. Publiczne linki kanału zachowują kod `share=` w playliście VLC.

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
