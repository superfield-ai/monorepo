use ui_core::app::FormApp;
use ui_core::form::{
    AutocompleteHint, FieldSchema, FieldType, FieldValue, Form, FormEvent, FormPath, FormSchema,
};
use ui_core::text::TextBuffer;
use ui_core::ui::{
    DragRequest, FileInputModel, KeyValueEntry, OverlayOptions, PickedFile, RegionRole, StatusTone,
    TableColumn, TableModel, TableState, TimelineEntry, Tone, Ui,
};
use ui_core::validation::ValidationRule;
use ui_core::Link;

#[derive(Clone, Copy, Debug)]
enum DemoMode {
    Login,
    Dynamic,
    Nested,
    SignIn,
    Checkout,
    Notifications,
    /// Exercises the interaction and layout machinery: a top bar, a sidebar with a collapsible, a sortable list
    /// with a drop zone whose moves wait for a mock server, and a modal dialog.
    Workspace,
    Upload,
    Roles,
    Banner,
}

#[derive(Clone, Copy, Debug)]
enum FormKind {
    Login,
    Register,
    Dynamic,
    Nested,
}

#[derive(Clone, Debug)]
struct PendingMock {
    id: u64,
    complete_at: f64,
    form: FormKind,
    fail: bool,
}

pub struct DemoApp {
    mode: DemoMode,
    login_email: TextBuffer,
    login_password: TextBuffer,
    dynamic_name: TextBuffer,
    dynamic_age: TextBuffer,
    dynamic_bio: TextBuffer,
    dynamic_subscribe: bool,
    nested_name: TextBuffer,
    nested_email: TextBuffer,
    nested_contacts: Vec<(TextBuffer, TextBuffer)>,
    login_form: Form,
    register_form: Form,
    dynamic_form: Form,
    nested_form: Form,
    pending: Vec<PendingMock>,
    status: Option<String>,
    auth_mode: usize,
    register_email: TextBuffer,
    register_password: TextBuffer,
    register_confirm: TextBuffer,
    register_role: String,
    // Scenario-specific state
    signin_email: TextBuffer,
    signin_password: TextBuffer,
    checkout_first_name: TextBuffer,
    checkout_last_name: TextBuffer,
    checkout_email: TextBuffer,
    checkout_address: TextBuffer,
    notif_email_enabled: bool,
    notif_sms_enabled: bool,
    // Workspace scenario state
    ws_items: Vec<String>,
    ws_archive: Vec<String>,
    /// A move the user asked for, and when the mock server confirms it.
    ws_pending: Option<(DragRequest, f64)>,
    ws_status: Option<String>,
    ws_dialog_open: bool,
    ws_note: TextBuffer,
    ws_projects_expanded: bool,
    snapshot_input: FileInputModel,
    received_file: Option<PickedFile>,
    roles_table: TableModel,
    roles_table_state: TableState,
    roles_tab: usize,
    roles_date: TextBuffer,
}

/// A 1,000-row queue: the table is virtualized, so the mirror holds only the
/// visible rows while `aria-rowcount` reports the full size.
/// The 150-character simulated-role message the cockpit shows. The banner must
/// wrap it, never clip it.
const BANNER_LONG: &str = "Simulated role: demo only. Actor attribution does not claim authenticated identity or production access control. Nothing here is a login or any grant.";

fn roles_table_model() -> TableModel {
    TableModel {
        columns: vec![
            TableColumn::new("ref", "Reference", true).with_filterable(true),
            TableColumn::new("owner", "Owner", true).with_filterable(true),
            TableColumn::new("age", "Age", false),
        ],
        rows: (0..1000)
            .map(|i| {
                vec![
                    format!("PO-{}-1", 1000 + i),
                    "ops-a".to_string(),
                    format!("{} days", i % 40),
                ]
            })
            .collect(),
    }
}

impl DemoApp {
    pub fn new() -> Self {
        Self {
            mode: DemoMode::Login,
            login_email: TextBuffer::new(""),
            login_password: TextBuffer::new(""),
            dynamic_name: TextBuffer::new(""),
            dynamic_age: TextBuffer::new(""),
            dynamic_bio: TextBuffer::new(""),
            dynamic_subscribe: false,
            nested_name: TextBuffer::new(""),
            nested_email: TextBuffer::new(""),
            nested_contacts: Vec::new(),
            login_form: Form::new(login_schema()),
            register_form: Form::new(register_schema()),
            dynamic_form: Form::new(dynamic_schema()),
            nested_form: Form::new(nested_schema()),
            pending: Vec::new(),
            status: None,
            auth_mode: 0,
            register_email: TextBuffer::new(""),
            register_password: TextBuffer::new(""),
            register_confirm: TextBuffer::new(""),
            register_role: "User".to_string(),
            signin_email: TextBuffer::new(""),
            signin_password: TextBuffer::new(""),
            checkout_first_name: TextBuffer::new(""),
            checkout_last_name: TextBuffer::new(""),
            checkout_email: TextBuffer::new(""),
            checkout_address: TextBuffer::new(""),
            notif_email_enabled: false,
            notif_sms_enabled: false,
            ws_items: vec![
                "Draft brief".to_string(),
                "Review".to_string(),
                "Ship".to_string(),
            ],
            ws_archive: Vec::new(),
            ws_pending: None,
            ws_status: None,
            ws_dialog_open: false,
            ws_note: TextBuffer::new(""),
            ws_projects_expanded: true,
            snapshot_input: FileInputModel::new("snapshot", "Receiving CSV")
                .with_accept("text/csv,.csv"),
            received_file: None,
            roles_table: roles_table_model(),
            roles_table_state: TableState::new(),
            roles_tab: 0,
            roles_date: TextBuffer::new("2026-10-13"),
        }
    }

    /// Switch the active scenario by name.  Called from WASM bindings when the
    /// host page reads the `?scenario=` query parameter.
    pub fn set_scenario(&mut self, scenario: &str) {
        self.mode = match scenario {
            "sign-in" => DemoMode::SignIn,
            "checkout" => DemoMode::Checkout,
            "notifications" => DemoMode::Notifications,
            "dynamic" => DemoMode::Dynamic,
            "nested" => DemoMode::Nested,
            "workspace" => DemoMode::Workspace,
            "upload" => DemoMode::Upload,
            "roles" => DemoMode::Roles,
            "banner" => DemoMode::Banner,
            _ => DemoMode::Login,
        };
    }

    fn build_login(&mut self, ui: &mut Ui, timestamp_ms: f64) {
        let options = vec!["Login".to_string(), "Register".to_string()];
        ui.radio_group("Auth Mode", &options, &mut self.auth_mode);
        if self.auth_mode == 0 {
            ui.label("Login");
            ui.text_input("Email", &mut self.login_email, "email@example.com");
            ui.text_input_masked("Password", &mut self.login_password, "password");
            if ui.button("Submit Login") {
                let mut form = self.login_form.clone();
                let _ = form.set_value(
                    &FormPath(vec!["email".into()]),
                    FieldValue::Text(self.login_email.text().to_string()),
                );
                let _ = form.set_value(
                    &FormPath(vec!["password".into()]),
                    FieldValue::Text(self.login_password.text().to_string()),
                );
                self.submit_form(FormKind::Login, &mut form, timestamp_ms);
                self.login_form = form;
            }
            ui.tooltip(
                "Submit Login",
                "Sends an optimistic login request with retry/backoff.",
            );
            let errors = Self::collect_errors(&self.login_form);
            let pending = Self::is_pending(&self.login_form);
            self.show_errors(ui, &errors);
            self.show_loading(ui, pending);
        } else {
            ui.label("Register");
            ui.text_input("Email", &mut self.register_email, "email@example.com");
            ui.text_input_masked("Password", &mut self.register_password, "password");
            ui.text_input_masked("Confirm Password", &mut self.register_confirm, "confirm");
            let roles = vec![
                "User".to_string(),
                "Admin".to_string(),
                "Viewer".to_string(),
            ];
            ui.select("Role", &roles, &mut self.register_role);
            if ui.button("Submit Register") {
                let mut form = self.register_form.clone();
                let _ = form.set_value(
                    &FormPath(vec!["email".into()]),
                    FieldValue::Text(self.register_email.text().to_string()),
                );
                let _ = form.set_value(
                    &FormPath(vec!["password".into()]),
                    FieldValue::Text(self.register_password.text().to_string()),
                );
                let _ = form.set_value(
                    &FormPath(vec!["confirm".into()]),
                    FieldValue::Text(self.register_confirm.text().to_string()),
                );
                let _ = form.set_value(
                    &FormPath(vec!["role".into()]),
                    FieldValue::Selection(self.register_role.clone()),
                );
                if self.register_password.text() != self.register_confirm.text() {
                    form.set_field_error(
                        &FormPath(vec!["confirm".into()]),
                        "Passwords do not match.",
                    );
                } else {
                    self.submit_form(FormKind::Register, &mut form, timestamp_ms);
                }
                self.register_form = form;
            }
            let errors = Self::collect_errors(&self.register_form);
            let pending = Self::is_pending(&self.register_form);
            self.show_errors(ui, &errors);
            self.show_loading(ui, pending);
        }
    }

    fn build_dynamic(&mut self, ui: &mut Ui, timestamp_ms: f64) {
        ui.label("Dynamic Validation");
        ui.text_input("Username", &mut self.dynamic_name, "user");
        ui.text_input("Age", &mut self.dynamic_age, "18");
        ui.text_input_multiline("Bio", &mut self.dynamic_bio, "multi-line bio", 80.0);
        ui.checkbox("Subscribe to updates", &mut self.dynamic_subscribe);
        if ui.button("Submit Profile") {
            let mut form = self.dynamic_form.clone();
            let _ = form.set_value(
                &FormPath(vec!["username".into()]),
                FieldValue::Text(self.dynamic_name.text().to_string()),
            );
            let age = self.dynamic_age.text().parse::<f64>().unwrap_or(0.0);
            let _ = form.set_value(&FormPath(vec!["age".into()]), FieldValue::Number(age));
            let _ = form.set_value(
                &FormPath(vec!["bio".into()]),
                FieldValue::Text(self.dynamic_bio.text().to_string()),
            );
            let _ = form.set_value(
                &FormPath(vec!["subscribe".into()]),
                FieldValue::Bool(self.dynamic_subscribe),
            );
            self.submit_form(FormKind::Dynamic, &mut form, timestamp_ms);
            self.dynamic_form = form;
        }
        let errors = Self::collect_errors(&self.dynamic_form);
        let pending = Self::is_pending(&self.dynamic_form);
        self.show_errors(ui, &errors);
        self.show_loading(ui, pending);
    }

    fn build_nested(&mut self, ui: &mut Ui, timestamp_ms: f64) {
        ui.label("Nested Groups");
        ui.text_input("Full Name", &mut self.nested_name, "Jane Doe");
        ui.text_input("Contact Email", &mut self.nested_email, "jane@domain.com");
        if ui.button("Add Contact") {
            self.nested_contacts
                .push((TextBuffer::new(""), TextBuffer::new("")));
            let _ = self.nested_form.add_repeat_group(
                &FormPath(vec!["contacts".into()]),
                vec![
                    FieldSchema {
                        id: "label".into(),
                        label: "Label".into(),
                        field_type: FieldType::Text,
                        rules: vec![ValidationRule::Required],
                        placeholder: None,
                        autocomplete: None,
                    },
                    FieldSchema {
                        id: "value".into(),
                        label: "Value".into(),
                        field_type: FieldType::Text,
                        rules: vec![ValidationRule::Email],
                        placeholder: None,
                        autocomplete: None,
                    },
                ],
            );
        }
        for (idx, (label, value)) in self.nested_contacts.iter_mut().enumerate() {
            ui.push_id(idx);
            ui.label(&format!("Contact {}", idx + 1));
            ui.text_input("Label", label, "Work");
            ui.text_input("Email", value, "name@domain.com");
            let _ = self.nested_form.set_value(
                &FormPath(vec!["contacts".into(), idx.to_string(), "label".into()]),
                FieldValue::Text(label.text().to_string()),
            );
            let _ = self.nested_form.set_value(
                &FormPath(vec!["contacts".into(), idx.to_string(), "value".into()]),
                FieldValue::Text(value.text().to_string()),
            );
            ui.pop_id();
        }
        if ui.button("Submit Nested") {
            let mut form = self.nested_form.clone();
            let _ = form.set_value(
                &FormPath(vec!["profile".into(), "name".into()]),
                FieldValue::Text(self.nested_name.text().to_string()),
            );
            let _ = form.set_value(
                &FormPath(vec!["profile".into(), "email".into()]),
                FieldValue::Text(self.nested_email.text().to_string()),
            );
            self.submit_form(FormKind::Nested, &mut form, timestamp_ms);
            self.nested_form = form;
        }
        let errors = Self::collect_errors(&self.nested_form);
        let pending = Self::is_pending(&self.nested_form);
        self.show_errors(ui, &errors);
        self.show_loading(ui, pending);
    }

    fn build_sign_in(&mut self, ui: &mut Ui) {
        ui.label("Sign In");
        ui.text_input("Email", &mut self.signin_email, "email@example.com");
        ui.text_input_masked("Password", &mut self.signin_password, "password");
        if ui.button("Sign in") {
            self.status = Some("Signing in...".to_string());
        }
        if let Some(status) = &self.status {
            ui.label(status);
        }
    }

    fn build_checkout(&mut self, ui: &mut Ui) {
        ui.label("Checkout");
        ui.text_input("First name", &mut self.checkout_first_name, "Jane");
        ui.text_input("Last name", &mut self.checkout_last_name, "Doe");
        ui.text_input("Email", &mut self.checkout_email, "email@example.com");
        ui.text_input("Address", &mut self.checkout_address, "123 Main St");
        if ui.button("Place order") {
            self.status = Some("Processing order...".to_string());
        }
        if let Some(status) = &self.status {
            ui.label(status);
        }
    }

    /// The last file delivered to the upload scenario, if any.
    pub fn received_file(&self) -> Option<&PickedFile> {
        self.received_file.as_ref()
    }

    fn build_upload(&mut self, ui: &mut Ui) {
        ui.label("Upload snapshot");
        if let Some(file) = ui.file_input(&self.snapshot_input) {
            self.status = Some(format!(
                "Received {} ({} bytes)",
                file.name,
                file.bytes.len()
            ));
            self.received_file = Some(file);
        }
        if let Some(status) = &self.status {
            ui.label(status);
        }
    }

    /// Renders one of every non-form view so the DOM mirror exposes table, row,
    /// cell, columnheader, list, listitem, banner, status, alert, link, tab
    /// (in a tablist), region and a date field (a named textbox).
    fn build_roles(&mut self, ui: &mut Ui) {
        ui.begin_region("Case PO-1042-1");
        ui.banner(Tone::Info, "Case is awaiting evidence");
        ui.banner(Tone::Error, "Upload failed");
        ui.status(StatusTone::Success, "Cleared");
        ui.link(&Link::new("Open case", "/cases/PO-1042-1"));
        let tabs = ["Overview", "History"].map(String::from);
        self.roles_tab = ui.tabs("Case sections", &tabs, self.roles_tab);
        ui.key_value_detail(&[
            KeyValueEntry::new("Owner", "ops-a"),
            KeyValueEntry::new("Status", "Detected"),
        ]);
        ui.timeline(&[
            TimelineEntry::new("2026-10-13T09:01:00Z", "ops-a", "Opened", None),
            TimelineEntry::new("2026-10-13T09:05:00Z", "ops-b", "Assigned", None),
        ]);
        ui.list(&["PO-1042-1".to_string(), "R-5501".to_string()]);
        ui.end_region();
        ui.date_field("Evaluation date", &mut self.roles_date);
        let response = ui.table(
            "Exception queue",
            &self.roles_table,
            &mut self.roles_table_state,
            160.0,
        );
        // Stand in for the server: echo the requested filters back.
        if let Some(filters) = response.filter_request {
            self.roles_table_state.set_echoed_filters(filters);
        }
    }

    fn build_notifications(&mut self, ui: &mut Ui) {
        ui.label("Notification Settings");
        ui.checkbox("Email notifications", &mut self.notif_email_enabled);
        ui.checkbox("SMS alerts", &mut self.notif_sms_enabled);
        if ui.button("Save changes") {
            self.status = Some("Settings saved.".to_string());
        }
        if let Some(status) = &self.status {
            ui.label(status);
        }
    }

    /// The workspace scenario. A drop or a keyboard move only asks the mock server; the list keeps its order
    /// until the server confirms 900 ms later. That is the behaviour the cdp-runner's drag tests check.
    fn build_workspace(&mut self, ui: &mut Ui, timestamp_ms: f64) {
        self.resolve_workspace_pending(timestamp_ms);

        ui.begin_top_bar("Workspace bar", 48.0);
        ui.begin_row();
        ui.label("Workspace");
        if ui.button("Open dialog") {
            self.ws_dialog_open = true;
        }
        ui.end_row();
        ui.end_top_bar();

        let height = ui.remaining_height();
        ui.begin_sidebar_layout("Workspace shell", 220.0, height, RegionRole::Navigation);
        if ui.begin_collapsible("Projects", &mut self.ws_projects_expanded) {
            if ui.button("Alpha") {
                self.ws_status = Some("Opened Alpha".to_string());
            }
            if ui.button("Beta") {
                self.ws_status = Some("Opened Beta".to_string());
            }
        }
        ui.end_collapsible();
        ui.begin_sidebar_main();
        ui.label("Tasks");
        let request = ui
            .sortable_list("Task list", &self.ws_items)
            .or_else(|| ui.drop_zone("Archive", 48.0));
        if let Some(request) = request {
            self.request_workspace_move(request, timestamp_ms);
        }
        if !self.ws_archive.is_empty() {
            ui.label(&format!("Archived: {}", self.ws_archive.join(", ")));
        }
        if let Some(status) = &self.ws_status {
            ui.label(status);
        }
        ui.end_sidebar_layout();

        if self.ws_dialog_open {
            let rect = ui.centered_rect(360.0, 220.0);
            let response = ui.begin_overlay("Confirm dialog", rect, OverlayOptions::dialog());
            ui.label("Confirm the change?");
            ui.text_input("Note", &mut self.ws_note, "optional note");
            ui.begin_row();
            if ui.button("Cancel") {
                self.ws_dialog_open = false;
            }
            if ui.button("Confirm") {
                self.ws_dialog_open = false;
                self.ws_status = Some("Confirmed".to_string());
            }
            ui.end_row();
            ui.end_overlay();
            if response.dismiss_requested {
                self.ws_dialog_open = false;
            }
        }
    }

    fn request_workspace_move(&mut self, request: DragRequest, timestamp_ms: f64) {
        if self.ws_pending.is_some() {
            self.ws_status = Some("A move is already waiting for the server.".to_string());
            return;
        }
        self.ws_status = Some(match &request {
            DragRequest::Reorder { from, to, .. } => format!(
                "Move requested: {} to position {}",
                self.ws_items[*from],
                to + 1
            ),
            DragRequest::MoveTo { item, zone, .. } => {
                format!("Move requested: {} to {}", item, zone)
            }
        });
        self.ws_pending = Some((request, timestamp_ms + 900.0));
    }

    fn resolve_workspace_pending(&mut self, now: f64) {
        let Some((request, complete_at)) = self.ws_pending.clone() else {
            return;
        };
        if now < complete_at {
            return;
        }
        self.ws_pending = None;
        match request {
            DragRequest::Reorder { from, to, .. } => {
                if from < self.ws_items.len() && to < self.ws_items.len() {
                    let item = self.ws_items.remove(from);
                    self.ws_items.insert(to, item.clone());
                    self.ws_status = Some(format!("Moved {} to position {}", item, to + 1));
                }
            }
            DragRequest::MoveTo { from_index, .. } => {
                if from_index < self.ws_items.len() {
                    let item = self.ws_items.remove(from_index);
                    self.ws_status = Some(format!("Moved {} to Archive", item));
                    self.ws_archive.push(item);
                }
            }
        }
    }

    fn submit_form(&mut self, kind: FormKind, form: &mut Form, timestamp_ms: f64) {
        let payload = serde_json::json!({ "timestamp": timestamp_ms });
        match form.start_submit(payload, 2) {
            Ok(FormEvent::SubmissionStarted(id)) => {
                self.pending.push(PendingMock {
                    id,
                    complete_at: timestamp_ms + 900.0,
                    form: kind,
                    fail: id % 2 == 0,
                });
                self.status = Some("Submitting...".to_string());
            }
            Err(FormEvent::ValidationFailed(errors)) => {
                self.status = Some(format!("Validation failed: {}", errors.len()));
            }
            _ => {}
        }
    }

    fn resolve_pending(&mut self, now: f64) {
        let mut remaining = Vec::new();
        for pending in &self.pending {
            if now >= pending.complete_at {
                let form = match pending.form {
                    FormKind::Login => &mut self.login_form,
                    FormKind::Register => &mut self.register_form,
                    FormKind::Dynamic => &mut self.dynamic_form,
                    FormKind::Nested => &mut self.nested_form,
                };
                if pending.fail {
                    let _ = form.apply_error(pending.id, "Server error", true);
                    self.status = Some("Server error, rolled back.".to_string());
                } else {
                    let _ = form.apply_success(pending.id);
                    self.status = Some("Saved successfully.".to_string());
                }
            } else {
                remaining.push(pending.clone());
            }
        }
        self.pending = remaining;
    }

    fn collect_errors(form: &Form) -> Vec<String> {
        form.state()
            .fields()
            .values()
            .flat_map(|field| field.errors.iter().cloned())
            .collect()
    }

    fn is_pending(form: &Form) -> bool {
        form.state().fields().values().any(|field| field.pending)
    }

    fn show_errors(&mut self, ui: &mut Ui, errors: &[String]) {
        for error in errors {
            let color = ui.theme().colors.error;
            ui.label_colored(error, color);
        }
    }

    fn show_loading(&mut self, ui: &mut Ui, pending: bool) {
        if pending {
            let color = ui.theme().colors.primary;
            ui.label_colored("Loading...", color);
        }
    }
}

impl FormApp for DemoApp {
    fn build(&mut self, ui: &mut Ui, _form: &mut Form) {
        let timestamp_ms = ui.time_ms();
        self.resolve_pending(timestamp_ms);

        // Scenario modes skip the main nav and render only their content.
        match self.mode {
            DemoMode::SignIn => {
                self.build_sign_in(ui);
                return;
            }
            DemoMode::Checkout => {
                self.build_checkout(ui);
                return;
            }
            DemoMode::Notifications => {
                self.build_notifications(ui);
                return;
            }
            DemoMode::Workspace => {
                self.build_workspace(ui, timestamp_ms);
                return;
            }
            DemoMode::Upload => {
                self.build_upload(ui);
                return;
            }
            DemoMode::Roles => {
                self.build_roles(ui);
                return;
            }
            DemoMode::Banner => {
                ui.banner(Tone::Warning, BANNER_LONG);
                ui.label("Below the banner");
                return;
            }
            _ => {}
        }

        ui.label("GPU Forms UI");
        if ui.button("Login/Register") {
            self.mode = DemoMode::Login;
        }
        if ui.button("Dynamic Validation") {
            self.mode = DemoMode::Dynamic;
        }
        if ui.button("Nested Groups") {
            self.mode = DemoMode::Nested;
        }

        match self.mode {
            DemoMode::Login => self.build_login(ui, timestamp_ms),
            DemoMode::Dynamic => self.build_dynamic(ui, timestamp_ms),
            DemoMode::Nested => self.build_nested(ui, timestamp_ms),
            _ => unreachable!(),
        }

        if let Some(status) = &self.status {
            ui.label(status);
        }
    }

    fn schema(&self) -> FormSchema {
        // The DemoApp manages multiple forms internally; we return the
        // login schema as the "primary" form for the runtime. The other
        // forms are owned by DemoApp itself.
        login_schema()
    }
}

fn login_schema() -> FormSchema {
    FormSchema::new("login")
        .field("email", FieldType::Text)
        .with_label("email", "Email")
        .required("email")
        .with_validation("email", ValidationRule::Email)
        .with_autocomplete("email", AutocompleteHint::Email)
        .field("password", FieldType::Text)
        .with_label("password", "Password")
        .required("password")
        .with_autocomplete("password", AutocompleteHint::CurrentPassword)
}

fn register_schema() -> FormSchema {
    FormSchema::new("register")
        .field("email", FieldType::Text)
        .with_label("email", "Email")
        .required("email")
        .with_validation("email", ValidationRule::Email)
        .with_autocomplete("email", AutocompleteHint::Email)
        .field("password", FieldType::Text)
        .with_label("password", "Password")
        .required("password")
        .with_autocomplete("password", AutocompleteHint::NewPassword)
        .field("confirm", FieldType::Text)
        .with_label("confirm", "Confirm Password")
        .required("confirm")
        .with_autocomplete("confirm", AutocompleteHint::NewPassword)
        .field(
            "role",
            FieldType::Select {
                options: vec!["User".into(), "Admin".into(), "Viewer".into()],
            },
        )
        .with_label("role", "Role")
}

fn dynamic_schema() -> FormSchema {
    FormSchema::new("dynamic")
        .field("username", FieldType::Text)
        .with_label("username", "Username")
        .required("username")
        .with_validation(
            "username",
            ValidationRule::Regex {
                pattern: "^[a-zA-Z0-9_]{3,16}$".into(),
            },
        )
        .field("age", FieldType::Number)
        .with_label("age", "Age")
        .with_validation(
            "age",
            ValidationRule::NumberRange {
                min: Some(13.0),
                max: Some(120.0),
            },
        )
        .field("bio", FieldType::Text)
        .with_label("bio", "Bio")
        .field("subscribe", FieldType::Checkbox)
        .with_label("subscribe", "Subscribe")
}

fn nested_schema() -> FormSchema {
    FormSchema::new("nested")
        .group("profile", |s| {
            s.field("name", FieldType::Text)
                .with_label("name", "Full Name")
                .required("name")
                .field("email", FieldType::Text)
                .with_label("email", "Contact Email")
                .with_validation("email", ValidationRule::Email)
        })
        .repeatable_group("contacts", |s| {
            s.field("label", FieldType::Text)
                .with_label("label", "Label")
                .required("label")
                .field("value", FieldType::Text)
                .with_label("value", "Value")
                .with_validation("value", ValidationRule::Email)
        })
}
