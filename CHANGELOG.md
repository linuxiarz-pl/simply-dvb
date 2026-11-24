# Changelog / Historia zmian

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
