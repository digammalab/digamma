//! User-facing qualification is scoped to evidence, never inferred from opening
//! a file or from a font name. Operational/input failures are not PDF classes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Document,
    Page,
    Object,
    Replacement,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Grade {
    #[default]
    Unchecked,
    Checking,
    OriginalA,
    CandidateA,
    AppliedA,
    ComplexB,
    UnavailableC,
    Paused,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Text,
    Object,
    Page,
    Reopen,
    Retry,
    Restart,
}
#[derive(Clone, Debug)]
pub struct Issue {
    pub code: String,
    pub scope: Scope,
    pub grade: Grade,
    pub title: &'static str,
    pub message: &'static str,
    pub action: &'static str,
    pub recovery: Recovery,
    pub known: bool,
}
impl Issue {
    pub fn from_code(code: &str, context: Scope) -> Self {
        use Grade as G;
        use Recovery as R;
        use Scope as S;
        let (scope, grade, title, message, recovery, action, known) = match code {
            "paragraph_notation" => (
                S::Replacement,
                G::Paused,
                "Составной знак PDF",
                "Части формулы или буквы с ударением связаны.",
                R::Text,
                "Оставьте знак целиком с исходным шрифтом и размером. Перенос поставьте до него или после.",
                true,
            ),
            "paragraph_glyph" => (
                S::Replacement,
                G::Paused,
                "Шрифт PDF",
                "Не удалось подтвердить символы в исходном шрифте.",
                R::Text,
                "Измените текст или выберите один шрифт для всего абзаца.",
                true,
            ),
            "paragraph_collision" => (
                S::Replacement,
                G::Paused,
                "Недостаточно места для переноса",
                "Текст пересекается с соседним блоком.",
                R::Text,
                "Расширьте рамку, уменьшите шрифт или переместите абзац.",
                true,
            ),
            "paragraph_fit" => (
                S::Replacement,
                G::Paused,
                "Текст не помещается",
                "Правка затрагивает соседний фрагмент.",
                R::Text,
                "Расширьте рамку или уменьшите размер шрифта.",
                true,
            ),
            "paragraph_reflow" => (
                S::Replacement,
                G::Paused,
                "Нужна новая вёрстка",
                "Эта правка нарушает границы исходных фрагментов.",
                R::Text,
                "Попробуйте изменить меньший фрагмент или явно выберите другой шрифт.",
                true,
            ),
            "paragraph_occluded" => (
                S::Object,
                G::UnavailableC,
                "Текст скрыт под изображением",
                "Изменение текстового слоя оставит старую надпись на скане.",
                R::Object,
                "Выберите «Корректор» и обведите нужный участок.",
                true,
            ),
            "paragraph_bounds" => (
                S::Replacement,
                G::Paused,
                "Абзац выходит за страницу",
                "Измените ширину рамки, размер текста или положение.",
                R::Text,
                "Проверьте границы блока.",
                true,
            ),
            "paragraph_mapping" | "paragraph_output" => (
                S::Replacement,
                G::Paused,
                "Точную замену подтвердить не удалось",
                "Разметка страницы или текст при проверке изменились.",
                R::Text,
                "Измените текст или используйте «Корректор» после отмены.",
                true,
            ),
            "paragraph_text_limit" => (
                S::Replacement,
                G::Paused,
                "Проверьте текст",
                "Допускается до 32 КиБ и 512 строк без управляющих символов.",
                R::Text,
                "Сократите абзац.",
                true,
            ),
            "type1_missing_glyph" => (
                S::Replacement,
                G::Paused,
                "Во встроенном шрифте нет нужных символов",
                "PDF содержит сокращённый шрифт. Для новых символов выберите подходящий шрифт с пометкой «ПК»; при доступной подстановке он выбирается автоматически.",
                R::Text,
                "Выберите другой шрифт или измените строку.",
                true,
            ),
            "type1_target_not_unique"
            | "type1_target_state"
            | "type1_color_space"
            | "type1_font_change_unavailable" => (
                S::Replacement,
                G::ComplexB,
                "Параметры этого объекта пока не поддержаны",
                "Редактор не смог подтвердить точную кодировку, состояние или выбранное оформление отдельной строки.",
                R::Text,
                "Верните исходные параметры или выберите другой текстовый объект.",
                true,
            ),
            "type1_operator_mismatch"
            | "type1_resources_changed"
            | "type1_other_stream_changed" => (
                S::Replacement,
                G::Paused,
                "Замена не прошла проверку сохранности",
                "Кандидат не принят: необходимо сохранить остальные операторы, ресурсы и соседние элементы страницы.",
                R::Text,
                "Измените строку или параметры. Текущая версия документа сохранена.",
                true,
            ),
            "replacement_outside_page" | "replacement_overlaps_text" => (
                S::Replacement,
                G::Paused,
                "Строка не помещается в доступном месте",
                "Новый текст выходит за страницу или перекрывает соседний текст. Исходная длина строки не ограничивает замену.",
                R::Text,
                "Уменьшите размер, выберите более узкий шрифт или сократите строку.",
                true,
            ),
            "system_font_missing_glyph" | "system_font_ambiguous_glyph" => (
                S::Replacement,
                G::Paused,
                "Нет доступного знака",
                "Не удалось встроить шрифт с нужными символами. Текст остался в черновике.",
                R::Text,
                "Выберите другой шрифт с пометкой «ПК».",
                true,
            ),
            "system_font_stale"
            | "system_font_read"
            | "system_font_limit"
            | "system_font_unsupported"
            | "system_font_embedding_permission"
            | "system_font_encode" => (
                S::Replacement,
                G::Paused,
                "Шрифт с ПК недоступен для этой правки",
                "Не удалось прочитать или встроить выбранный TrueType-шрифт. Текущая версия PDF сохранена.",
                R::Text,
                "Выберите другой шрифт. После установки или обновления шрифтов перезапустите программу.",
                true,
            ),
            "format_invalid_position" => (
                S::Replacement,
                G::Paused,
                "Проверьте смещение текста",
                "Укажите число от −10000 до 10000 пунктов. Допускаются дробные значения с точкой или запятой.",
                R::Text,
                "X: плюс вправо, минус влево. Y: плюс вниз, минус вверх. Исправьте число.",
                true,
            ),
            "format_position_transform" => (
                S::Replacement,
                G::ComplexB,
                "Положение этого объекта пока не поддержано",
                "Преобразование координат не позволяет надёжно применить смещение.",
                R::Text,
                "Верните X и Y к нулю или выберите другой объект.",
                true,
            ),
            "format_invalid_color" => (
                S::Replacement,
                G::Paused,
                "Проверьте цвет текста",
                "Укажите шесть шестнадцатеричных цифр: например #2563EB. Прозрачность не меняется.",
                R::Text,
                "Исправьте HEX или выберите цвет в палитре.",
                true,
            ),
            "format_default_rgb" => (
                S::Replacement,
                G::ComplexB,
                "Цветовое пространство пока не поддержано",
                "В этом PDF обычный RGB переопределён через DefaultRGB. Выбранный цвет нельзя надёжно применить в текущем профиле.",
                R::Text,
                "Верните «Исходный» цвет. Текст, шрифт и размер можно проверить отдельно.",
                true,
            ),
            "invalid_device_color" => (
                S::Page,
                G::UnavailableC,
                "Некорректный цвет в содержимом страницы",
                "Количество или значения компонентов цвета не прошли строгую проверку.",
                R::Page,
                "Оставьте страницу в просмотре или выберите другую поддержанную страницу.",
                true,
            ),
            "format_invalid_size" => (
                S::Replacement,
                G::Paused,
                "Проверьте размер шрифта",
                "Укажите число от 1 до 144 пунктов. Допускаются дробные значения с точкой или запятой.",
                R::Text,
                "Исправьте размер.",
                true,
            ),
            "format_stale_font" | "format_invalid_font" | "format_font_unqualified" => (
                S::Replacement,
                G::Paused,
                "Шрифт недоступен для этой замены",
                "Выбранный шрифт должен принадлежать текущей странице и поддержанному профилю. Подстановка произвольных системных шрифтов пока не подключена.",
                R::Text,
                "Выберите исходный или другой доступный шрифт.",
                true,
            ),
            "format_native_style_mismatch"
            | "format_independent_style_mismatch"
            | "format_native_color_mismatch"
            | "format_independent_color_mismatch"
            | "format_content_encode"
            | "format_pdf_encode"
            | "format_show_operand" => (
                S::Replacement,
                G::Paused,
                "Форматирование не прошло проверку",
                "Результат не принят: не удалось подтвердить точный шрифт, размер, положение или сохранность текстового состояния.",
                R::Text,
                "Измените параметры или верните исходный шрифт и размер. Текущий документ сохранён.",
                true,
            ),
            "history_integrity" => (
                S::Document,
                G::Paused,
                "Не удалось восстановить версию PDF",
                "Проверка содержимого не прошла. Текущая версия и история остались без изменений.",
                R::Retry,
                "Сохраните текущую версию в отдельный файл.",
                true,
            ),
            "nothing_to_undo" | "nothing_to_redo" => (
                S::Document,
                G::Paused,
                "Нет доступного шага истории",
                "В этой сессии нет сохранённого шага в выбранном направлении. Документ не изменён.",
                R::Retry,
                "Можно продолжать просмотр или новую правку.",
                true,
            ),
            "candidate_already_pending" => (
                S::Replacement,
                G::Paused,
                "Завершите правку",
                "История применяется только к подтверждённым изменениям. Текущий кандидат не отменяется автоматически.",
                R::Text,
                "Завершите или отмените правку, затем используйте историю.",
                true,
            ),
            "native_error" => (
                context,
                G::Paused,
                "Не удалось проверить объект в PDF-модуле",
                "Модуль PDF вернул ошибку. Правка не подтверждена; это не доказывает повреждение всего документа.",
                R::Page,
                "Продолжайте доступный просмотр или выберите другую страницу.",
                true,
            ),
            "text_show_without_qualified_position"
            | "unqualified_line_position"
            | "transparent_extgstate" => (
                S::Page,
                G::ComplexB,
                "Параметры текста не квалифицированы",
                "Положение или прозрачность текста выходят за проверенный профиль замены.",
                R::Page,
                "Продолжайте просмотр или выберите другую страницу.",
                true,
            ),
            "unqualified_cmap_codespace"
            | "unqualified_cmap_type"
            | "vertical_cmap"
            | "incomplete_cmap"
            | "malformed_cmap_block"
            | "cmap_range_array_count_mismatch"
            | "cmap_range_overflow"
            | "overlapping_cid_widths" => (
                S::Page,
                G::ComplexB,
                "Таблица символов не квалифицирована",
                "Не удалось подтвердить однозначную кодировку или метрики шрифта. Замена отключена для этой страницы.",
                R::Page,
                "Выберите другую страницу или авторский исходник.",
                true,
            ),
            "encrypted_document" | "document_is_encrypted" => (
                S::Document,
                G::UnavailableC,
                "PDF защищён шифрованием",
                "Правка зашифрованных PDF в этой версии отключена. Доступный просмотр сохраняется.",
                R::Reopen,
                "Для правки используйте авторский исходник документа.",
                true,
            ),
            "signature_present" | "signature_marker" | "signature_marker_present" => (
                S::Document,
                G::UnavailableC,
                "Обнаружены признаки цифровой подписи",
                "В PDF есть поля или признаки подписи. Её подлинность не проверялась; правка отключена, чтобы сохранить структуру документа.",
                R::Reopen,
                "Продолжайте просмотр. Для изменений используйте авторский исходник без подписи.",
                true,
            ),
            "djvu_read_only" => (
                S::Document,
                G::UnavailableC,
                "DjVu — только просмотр",
                "Правка текста DjVu не поддерживается.",
                R::Reopen,
                "Откройте поддерживаемый PDF для замены текста.",
                true,
            ),
            "reply_duplicate" => (
                context,
                G::Paused,
                "Такой ответ уже есть",
                "У этой пометки уже есть такой же ответ с тем же автором.",
                R::Text,
                "Измените текст или закройте форму.",
                true,
            ),
            "reply_locked" | "reply_invalid" => (
                context,
                G::ComplexB,
                "Не удалось связать ответ",
                "Запись заблокирована или связь с исходной пометкой неоднозначна.",
                R::Text,
                "Выберите другую заметку или подсветку.",
                true,
            ),
            "reply_limit" => (
                context,
                G::Paused,
                "Достигнут предел ответов",
                "Новая запись должна помещаться в поддерживаемый PDF и список пометок страницы.",
                R::Page,
                "Попробуйте другой документ или страницу.",
                true,
            ),
            "reply_position" => (
                context,
                G::Paused,
                "Нет места для значка ответа",
                "Значок должен помещаться на странице с отступом от других пометок.",
                R::Page,
                "Выберите свободное место на миниатюре или нажмите «Авто».",
                true,
            ),
            "annotation_type_unsupported"
            | "annotation_linked_unsupported"
            | "annotation_locked"
            | "annotation_text_encoding" => (
                S::Replacement,
                G::ComplexB,
                "Эту пометку пока нельзя редактировать",
                "Поддержаны выделения и текстовые заметки, в том числе с парным всплывающим окном. Пометки с ответами, блокировкой или повреждёнными связями защищены.",
                R::Text,
                "Выберите другую пометку. Просмотр и копирование комментария остаются доступны.",
                true,
            ),
            "annotation_miss" => (
                S::Replacement,
                G::ComplexB,
                "Здесь нет пометки",
                "Нажмите на линию, контур или значок пометки.",
                R::Text,
                "Esc возвращает к выделению текста.",
                true,
            ),
            "annotation_stale_selection" => (
                S::Replacement,
                G::Paused,
                "Выбор пометки устарел",
                "Нужно заново прочитать точную пометку текущей версии PDF.",
                R::Text,
                "Обновите список комментариев и выберите пометку заново.",
                true,
            ),
            "annotation_text_limit" => (
                context,
                G::Paused,
                "Проверьте текст пометки",
                "Автор — до 1024 UTF-8 байт, комментарий — до 8192; служебные символы в имени автора не допускаются.",
                R::Text,
                "Исправьте текст.",
                true,
            ),
            "annotation_invalid_position" => (
                context,
                G::Paused,
                "Проверьте смещение пометки",
                "X/Y задаются конечными числами от −10000 до 10000 пунктов; слишком малое смещение может не представляться в PDF.",
                R::Text,
                "Введите корректные X/Y.",
                true,
            ),
            "annotation_position_outside_page" => (
                context,
                G::Paused,
                "Пометка выходит за страницу",
                "Новая рамка и все области подсветки должны помещаться на странице; для скруглённых краёв подсветки может понадобиться небольшой отступ.",
                R::Text,
                "Уменьшите смещение X/Y.",
                true,
            ),
            "annotation_geometry" | "annotation_count_limit" => (
                context,
                G::Paused,
                "Не удалось разместить пометку",
                "Нужны точные области и корректный appearance пометки: до 256 прямоугольников и до 4096 аннотаций на странице.",
                R::Page,
                "Сократите выделение или выберите другое место.",
                true,
            ),
            "annotation_encode" | "annotation_original_changed" | "annotation_output_mismatch" => (
                context,
                G::Paused,
                "Пометка не прошла проверку",
                "Проверка сохранности документа отклонила кандидат. Текущая версия PDF не изменена.",
                R::Retry,
                "Черновик комментария сохранён; можно повторить подготовку или отменить его.",
                true,
            ),
            "view_page_limit" => (
                S::Document,
                G::Paused,
                "Превышен предел страниц для правки",
                "Не удалось получить номер страницы для правки.",
                R::Reopen,
                "Проверьте структуру документа.",
                true,
            ),
            "pdf_memory_budget" => (
                S::Document,
                G::Paused,
                "PDF слишком большой для правки",
                "Для безопасной правки этого PDF недостаточно памяти. Просмотр доступен.",
                R::Reopen,
                "Для правки используйте меньший исходник и откройте его заново.",
                true,
            ),
            "view_snapshot_budget" => (
                S::Document,
                G::Paused,
                "Не хватило памяти для снимка правки",
                "При открытии этой вкладки не удалось выделить её снимок в общем бюджете. Это не признак неподдерживаемой структуры PDF.",
                R::Reopen,
                "Закройте другие документы и переоткройте этот PDF.",
                true,
            ),
            "view_snapshot_io" | "source_io_error" => (
                S::Document,
                G::Paused,
                "Исходный файл недоступен",
                "Не удалось прочитать исходный файл для проверки правки. Уже открытый документ остаётся в текущем состоянии.",
                R::Reopen,
                "Проверьте доступность файла и переоткройте PDF; текущую сессию закрывайте только осознанно.",
                true,
            ),
            "view_snapshot_unavailable" => (
                S::Document,
                G::Paused,
                "Снимок для правки недоступен",
                "Не удалось закрепить отображаемые байты для правки. Причина не выдаётся за превышение лимита или класс PDF.",
                R::Reopen,
                "Закройте другие документы и переоткройте этот файл для повторной проверки.",
                true,
            ),
            "edit_document_limit" => (
                S::Document,
                G::Paused,
                "Открыты 4 PDF для правки",
                "Можно одновременно править до четырёх PDF. Эту вкладку по-прежнему можно читать.",
                R::Retry,
                "Сохраните изменения, закройте один из редактируемых PDF и снова нажмите «Правка PDF».",
                true,
            ),
            "session_memory_or_count_limit" => (
                S::Document,
                G::Paused,
                "Недостаточно памяти для правки",
                "Достигнут общий лимит памяти для снимков PDF. Эту вкладку по-прежнему можно читать.",
                R::Retry,
                "Закройте другой документ с правкой и снова нажмите «Правка PDF».",
                true,
            ),
            "source_changed" | "source_conflicted" => (
                S::Document,
                G::Paused,
                "Исходник изменился снаружи",
                "Текущая сессия и применённые изменения сохранены в памяти, но новая правка заблокирована из-за несовпадения с исходником.",
                R::Reopen,
                "Сохраните нужные изменения через «Сохранить копию» под новым именем. Для дальнейшей правки откройте копию.",
                true,
            ),
            // These limits cover the whole document, so another page will not help.
            "integrity_structure_exceeds_limit" | "too_many_pdf_objects" => (
                context,
                G::Paused,
                "Документ слишком сложен для проверки сохранности",
                "Число объектов или структура всего документа превышает предел проверки. Это не доказательство повреждения PDF.",
                if context == S::Document {
                    R::Reopen
                } else {
                    R::Page
                },
                "Скопируйте диагностику и приложите её к сообщению об ошибке.",
                true,
            ),
            "page_rotation_or_boxes" | "nondefault_user_unit" => (
                S::Page,
                G::ComplexB,
                "Неподдержанные координаты страницы",
                "Замена текста на страницах с поворотом или обрезкой пока не поддержана. Пометки на них работают, кроме страниц с нестандартным масштабом координат.",
                R::Page,
                "Выберите другую страницу или продолжайте просмотр.",
                true,
            ),
            "no_standalone_text" | "page_has_no_content" => (
                S::Page,
                G::UnavailableC,
                "Нет отдельного текстового объекта",
                "На странице не найден доступный для замены текстовый объект. Возможны изображение, текст в кривых или вложенная композиция; это не автоматическая проверка наличия OCR.",
                R::Page,
                "Продолжайте читать/искать доступный текст или выберите другую страницу. OCR и правка кривых пока недоступны.",
                true,
            ),
            "not_root_text" => (
                S::Object,
                G::UnavailableC,
                "Выбран не текстовый объект",
                "Изображения, кривые и вложенные композиции не заменяются через текстовое поле.",
                R::Object,
                "Нажмите непосредственно на отдельный текстовый объект.",
                true,
            ),
            "object_transform_or_bounds"
            | "transformed_text_matrix"
            | "transformed_graphics_matrix" => (
                context,
                G::ComplexB,
                "Сложное преобразование текста",
                "Текст использует масштаб, поворот, скос или неподдержанные границы. Такая правка пока отключена.",
                R::Page,
                "Выберите другой объект/страницу или продолжайте просмотр.",
                true,
            ),
            "transparency_or_render_mode"
            | "nondefault_text_render_mode"
            | "page_transparency_group" => (
                S::Page,
                G::ComplexB,
                "Сложный способ отображения текста",
                "Прозрачный, контурный, невидимый текст или группа прозрачности не входят в проверенный профиль замены.",
                R::Page,
                "Используйте другую страницу или авторский исходник.",
                true,
            ),
            "nondefault_text_spacing"
            | "nondefault_horizontal_scale"
            | "nondefault_text_rise"
            | "tj_position_adjustment" => (
                S::Page,
                G::ComplexB,
                "Сложная расстановка символов",
                "Страница использует дополнительные интервалы, сдвиги или поштучное позиционирование символов. Сохранение такого расположения пока не подтверждено.",
                R::Page,
                "Выберите другую страницу; текущий текст и просмотр не изменены.",
                true,
            ),
            "cross_stream_graphics_or_text_state" | "cross_stream_nondefault_state" => (
                S::Page,
                G::ComplexB,
                "Текст разделён между потоками страницы",
                "Параметры текста или графики продолжаются в другом потоке PDF. Текущая версия не подтверждает сохранность такой композиции при замене.",
                R::Page,
                "Продолжайте просмотр или используйте авторский исходник.",
                true,
            ),
            "subset_font_requires_encoding_audit" => (
                S::Page,
                G::ComplexB,
                "Встроено подмножество шрифта",
                "PDF содержит только часть исходного шрифта. Без проверки дополнительных соответствий нельзя обещать корректную замену.",
                R::Page,
                "Выберите другую страницу или используйте авторский исходник с полным шрифтом.",
                true,
            ),
            "unqualified_simple_font_encoding"
            | "simple_font_overrides_require_audit"
            | "unqualified_composite_encoding"
            | "unqualified_descendant_fonts"
            | "unqualified_cid_font_type"
            | "custom_cid_to_gid_map"
            | "vertical_font_metrics"
            | "embedded_truetype_required"
            | "unreadable_truetype_program"
            | "variable_or_non_glyf_font"
            | "missing_tounicode"
            | "external_cmap_requires_audit"
            | "unqualified_cmap_operator"
            | "non_ascii_standard_font_content"
            | "odd_length_identity_h_string"
            | "content_cid_missing_from_tounicode"
            | "unqualified_external_font" => (
                S::Page,
                G::ComplexB,
                "Шрифт или кодировка не квалифицированы",
                "Способ хранения шрифта и соответствий символов не входит в проверенный профиль. Подстановка другого шрифта автоматически не выполняется.",
                R::Page,
                "Используйте другую страницу или авторский исходник.",
                true,
            ),
            "duplicate_cid_in_tounicode"
            | "ambiguous_unicode_to_cid"
            | "cmap_requires_two_byte_codes"
            | "cmap_requires_single_unicode_scalar"
            | "cmap_requires_single_unicode_assignment"
            | "cmap_requires_horizontal_identity"
            | "invalid_tounicode_utf16"
            | "malformed_cmap_program"
            | "cmap_entry_count_mismatch"
            | "empty_cmap_block"
            | "invalid_cmap_hex"
            | "invalid_cmap_range" => (
                S::Page,
                G::ComplexB,
                "Неоднозначная таблица символов",
                "Не удалось подтвердить однозначное соответствие текста символам встроенного шрифта. Просмотр может работать, но замена отключена.",
                R::Page,
                "Используйте авторский исходник или другую страницу.",
                true,
            ),
            "russian_requires_embedded_font" => (
                context,
                G::ComplexB,
                "Для этих символов нужен встроенный шрифт",
                "Выбранный стандартный шрифт проверен только для печатного ASCII. Для остальных символов нужна подтверждённая таблица кодировки.",
                if context == S::Replacement {
                    R::Text
                } else {
                    R::Object
                },
                "Для этой замены используйте печатный ASCII либо выберите объект с подходящим встроенным шрифтом.",
                true,
            ),
            "replacement_not_encodable"
            | "missing_glyphs"
            | "missing_font_advance"
            | "colored_glyph_requires_audit"
            | "cid_to_glyph_disagrees_with_font_cmap"
            | "pdf_width_disagrees_with_font" => (
                context,
                G::ComplexB,
                "Шрифт не подтверждает эту строку",
                "Для используемых символов отсутствуют подходящие глифы, соответствия или согласованные метрики. Это не разрешает заменить шрифт автоматически.",
                if context == S::Replacement {
                    R::Text
                } else {
                    R::Page
                },
                "Измените строку, если поле доступно, либо выберите другую страницу.",
                true,
            ),
            "replacement_exceeds_bounds" => (
                S::Replacement,
                G::Paused,
                "Строка не помещается в объект",
                "Новый текст выходит за исходные границы. Это ограничение конкретной замены, а не класс всего PDF.",
                R::Text,
                "Уменьшите размер или сократите строку.",
                true,
            ),
            "unqualified_request_text" => (
                context,
                G::Paused,
                "Неподдержанные символы или длина строки",
                "Введите непустую строку до 1024 байт UTF-8. Латиница, кириллица, греческие буквы, индексы и научные символы требуют подходящего шрифта. Переносы строк и эмодзи не поддерживаются.",
                R::Text,
                "Измените строку. Для исходного неподдержанного текста выберите другой объект.",
                true,
            ),
            "no_change" => (
                S::Replacement,
                G::Paused,
                "Текст не изменён",
                "Исходная и новая строки совпадают.",
                R::Text,
                "Измените строку перед сохранением.",
                true,
            ),
            "clip_path_requires_audit"
            | "xobject_or_inline_image_requires_audit"
            | "marked_or_compatibility_content_requires_audit"
            | "unqualified_content_operator"
            | "unqualified_extgstate"
            | "nondefault_extgstate" => (
                S::Page,
                G::UnavailableC,
                "Структура страницы не поддерживается",
                "Обрезка, вложенные объекты, служебная разметка или графические параметры выходят за проверенный профиль. Изменения не применены.",
                R::Page,
                "Продолжайте просмотр или выберите другую страницу.",
                true,
            ),
            "expected_text_run_not_unique"
            | "native_selection_not_unique_or_stale"
            | "object_fingerprint_mismatch"
            | "invalid_object_index" => (
                S::Object,
                G::UnavailableC,
                "Объект не удалось однозначно связать с текстом",
                "Выбор устарел либо на странице есть неоднозначные записи. Замена по приблизительному совпадению не выполняется.",
                R::Object,
                "Отмените выбор и нажмите на другой отдельный объект.",
                true,
            ),
            "native_geometry_or_font_disagrees_with_audit"
            | "native_font_program_disagrees_with_audit" => (
                S::Object,
                G::UnavailableC,
                "Проверки объекта не согласуются",
                "Не совпали данные текста, геометрии или шрифта при независимой проверке. Исходный и текущий документ не менялись.",
                R::Object,
                "Используйте другой объект или авторский исходник.",
                true,
            ),
            "native_object_count_changed"
            | "native_neighbor_changed"
            | "native_target_style_changed"
            | "independent_output_run_count_mismatch"
            | "independent_output_run_mismatch"
            | "independent_output_integrity_mismatch"
            | "view_candidate_open"
            | "view_candidate_pages"
            | "view_candidate_empty" => (
                S::Document,
                G::UnavailableC,
                "Результат не прошёл проверку сохранности",
                "Проверка результата обнаружила несоответствие. Кандидат не применяется, текущая сессия сохраняется; дальнейшая правка этого открытия отключена.",
                R::Reopen,
                "Продолжайте просмотр. Для новой проверки переоткройте PDF, учитывая несохранённые изменения сессии.",
                true,
            ),
            "worker_disconnected" | "missing_pdfium" | "wrong_owner_thread" => (
                S::Document,
                G::Paused,
                "Модуль правки недоступен",
                "Не удалось выполнить операцию в модуле документов. Это не классификация содержимого PDF.",
                R::Restart,
                "Закройте и откройте программу, учитывая несохранённые изменения текущей сессии.",
                true,
            ),
            "stale_revision"
            | "stale_incarnation"
            | "stale_candidate"
            | "candidate_not_pending"
            | "session_closed"
            | "unknown_view_identity" => (
                context,
                G::Paused,
                "Данные выбора устарели",
                "Ответ относится к другой версии документа или к уже отменённому выбору. Он не применяется.",
                R::Object,
                "Выберите объект заново.",
                true,
            ),
            "cancelled" => (
                context,
                G::Unchecked,
                "Операция отменена",
                "Неподтверждённая правка отменена. Текущий документ сохранён.",
                R::Object,
                "Можно выбрать объект заново.",
                true,
            ),
            "too_many_content_operations" => (
                context,
                G::Paused,
                "Слишком сложная графика",
                "В потоке страницы больше 50 000 команд. Такой поток доступен для чтения, но его правка не поддерживается.",
                R::Page,
                "Попробуйте другую страницу или упростите графику в исходном документе.",
                true,
            ),
            "decoded_stream_or_filter_limit" => (
                context,
                G::Paused,
                "Не удалось распаковать данные страницы",
                "Размер распакованных данных превышает лимит проверки или способ сжатия не поддерживается.",
                R::Page,
                "Попробуйте другую страницу или повторный экспорт PDF из исходной программы.",
                true,
            ),
            _ if code.ends_with("_limit")
                || code.starts_with("too_many_")
                || code == "too_many_text_runs_or_bytes" =>
            {
                (
                    context,
                    G::Paused,
                    "Превышен предел проверки",
                    "Объём данных или сложность превышает ограничение текущей проверки. Это не доказательство повреждения PDF.",
                    R::Page,
                    "Выберите менее сложную страницу или используйте авторский исходник.",
                    true,
                )
            }
            _ if code == "pdf_parse_error"
                || code.starts_with("invalid_")
                || code.starts_with("missing_")
                || code.starts_with("cyclic_")
                || code.starts_with("unbalanced_") =>
            {
                (
                    context,
                    G::UnavailableC,
                    "Структура не прошла проверку правки",
                    "Строгая проверка не смогла прочитать структуру PDF или выбранной страницы. Доступный просмотр сохраняется; успешный просмотр сам по себе не подтверждает редактируемость.",
                    if context == S::Document {
                        R::Reopen
                    } else {
                        R::Page
                    },
                    "Продолжайте просмотр или используйте исправный авторский исходник.",
                    true,
                )
            }
            _ => (
                context,
                G::UnavailableC,
                "Правка не подтверждена",
                "Для этого случая нет подтверждённого способа безопасной замены. Кандидат не применяется; текущий документ остаётся доступен для просмотра.",
                if context == S::Document {
                    R::Reopen
                } else {
                    R::Object
                },
                "Выберите другой объект или используйте авторский исходник.",
                false,
            ),
        };
        Self {
            code: code.into(),
            scope,
            grade,
            title,
            message,
            action,
            recovery,
            known,
        }
    }
    pub fn locks_document(&self) -> bool {
        self.scope == Scope::Document && !matches!(self.recovery, Recovery::Retry)
    }
    pub fn label(&self, page: u32) -> String {
        label(self.scope, self.grade, page)
    }
}
pub fn label(scope: Scope, grade: Grade, page: u32) -> String {
    let subject = match scope {
        Scope::Document => "Документ".into(),
        Scope::Page => format!("Страница {page}"),
        Scope::Object => format!("Объект на стр. {page}"),
        Scope::Replacement => format!("Замена на стр. {page}"),
    };
    let state = match grade {
        Grade::Unchecked => "ещё не проверено",
        Grade::Checking => "проверяем…",
        Grade::OriginalA => "A · исходный объект проверен",
        Grade::CandidateA => "A · замена проверена",
        Grade::AppliedA => "A · последняя замена применена",
        Grade::ComplexB => "B · сложный случай",
        Grade::UnavailableC => "C · правка отключена",
        Grade::Paused => "проверка недоступна",
    };
    format!("{subject}: {state}")
}
