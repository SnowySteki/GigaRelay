use std::{
    cell::{Cell, OnceCell, RefCell},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, ensure};
use naui_winui3::{
    IWindowNative,
    Microsoft::UI::{
        Dispatching::{DispatcherQueue, DispatcherQueueHandler, DispatcherQueueTimer},
        Windowing::{AppWindow, AppWindowClosingEventArgs, OverlappedPresenter},
        Xaml::{
            Automation::AutomationProperties,
            Controls::{
                Button, ContentDialog, ContentDialogResult, ProgressBar, StackPanel, TextBlock,
                TextBox, TextChangedEventHandler, ToolTipService,
            },
            DragEventHandler, ElementTheme, FocusState, FrameworkElement,
            Input::KeyEventHandler,
            Markup::XamlReader,
            Media::MicaBackdrop,
            RoutedEventHandler, Visibility, Window, XamlRoot, XamlRootChangedEventArgs,
        },
    },
};
use windows::{
    ApplicationModel::DataTransfer::{DataPackageOperation, StandardDataFormats},
    Foundation::{IReference, PropertyValue, TimeSpan, TypedEventHandler},
    Graphics::{RectInt32, SizeInt32},
    System::VirtualKey,
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        UI::HiDpi::GetDpiForWindow,
    },
};
use windows_core::{HSTRING, IInspectable, Interface, h};

use crate::{
    archive::{self, Phase, Progress},
    runtime, shell, upload,
};

// XAML objects stay on the STA. Workers share only progress and owned paths.
thread_local! {
    static UI: OnceCell<Ui> = const { OnceCell::new() };
}

struct Ui {
    window: Window,
    root: FrameworkElement,
    error_message: TextBlock,
    hwnd: HWND,
    scale: Cell<f64>,
    folders: RefCell<Vec<PathBuf>>,
    existing_zip: RefCell<Option<PathBuf>>,
    chosen_destination: RefCell<Option<PathBuf>>,
    pending_replace: RefCell<Option<PathBuf>>,
    message: RefCell<String>,
    timer: DispatcherQueueTimer,
    copy_timer: DispatcherQueueTimer,
    job: RefCell<Option<Job>>,
}

struct Job {
    progress: Arc<Progress>,
    worker: JoinHandle<Result<(String, String)>>,
    path: PathBuf,
}

// A manual choice wins until the selection is cleared. Otherwise keep the
// ZIP beside the first folder, even if the first item is later removed.
fn zip_destination<'a>(chosen: Option<&'a Path>, folders: &'a [PathBuf]) -> Option<&'a Path> {
    chosen.or_else(|| folders.first()?.parent())
}

fn centered(area: RECT, scale: f64) -> RectInt32 {
    let width = ((600. * scale) as i32).min(area.right - area.left);
    let height = ((610. * scale) as i32).min(area.bottom - area.top);
    RectInt32 {
        X: area.left + (area.right - area.left - width) / 2,
        Y: area.top + (area.bottom - area.top - height) / 2,
        Width: width,
        Height: height,
    }
}

fn apply_scale(app: &AppWindow, hwnd: HWND, scale: f64) -> Result<()> {
    if let Ok(presenter) = app.Presenter()?.cast::<OverlappedPresenter>() {
        let _ = presenter.SetPreferredMinimumWidth(
            &PropertyValue::CreateInt32((460. * scale).round() as i32)?
                .cast::<IReference<i32>>()?,
        );
        let _ = presenter.SetPreferredMinimumHeight(
            &PropertyValue::CreateInt32((380. * scale).round() as i32)?
                .cast::<IReference<i32>>()?,
        );
    }
    let _ = shell::set_icon(hwnd, scale);
    Ok(())
}

fn format_progress(sent: u64, total: u64) -> (String, f64) {
    let pct = (100. * sent as f64 / total.max(1) as f64).min(100.);
    let detail = if total < 1024 {
        format!("{sent} of {total} bytes  ·  {pct:.0}%")
    } else if total < 1024 * 1024 {
        format!(
            "{:.1} of {:.1} KiB  ·  {pct:.0}%",
            sent as f64 / 1024.,
            total as f64 / 1024.
        )
    } else if total < 1024 * 1024 * 1024 {
        format!(
            "{:.1} of {:.1} MiB  ·  {pct:.0}%",
            sent as f64 / (1024. * 1024.),
            total as f64 / (1024. * 1024.)
        )
    } else {
        format!(
            "{:.2} of {:.2} GiB  ·  {pct:.0}%",
            sent as f64 / (1024. * 1024. * 1024.),
            total as f64 / (1024. * 1024. * 1024.)
        )
    };
    (detail, pct)
}

pub fn launch() -> Result<()> {
    let window = Window::new().context("Creating the WinUI window")?;
    window.SetTitle(h!("GigaRelay"))?;
    if let Ok(mica) = MicaBackdrop::new() {
        let _ = window.SetSystemBackdrop(&mica);
    }
    let root = XamlReader::Load(&HSTRING::from(include_str!("MainWindow.xaml")))
        .context("Loading MainWindow.xaml")?
        .cast::<FrameworkElement>()?;
    window.SetContent(&root)?;
    // The Window owns its native handle for the lifetime of this Ui.
    let hwnd = unsafe { window.cast::<IWindowNative>()?.WindowHandle()? };
    let dpi_scale = || unsafe { GetDpiForWindow(hwnd) } as f64 / 96.;
    let app = window.AppWindow()?;
    let mut scale = dpi_scale();
    if let Some(area) = shell::cursor_work_area() {
        app.MoveAndResize(centered(area, scale))?;
        // A different monitor may have a different scale. Recheck before showing.
        let actual = dpi_scale();
        if actual != scale {
            scale = actual;
            app.MoveAndResize(centered(area, scale))?;
        }
    } else {
        app.Resize(SizeInt32 {
            Width: (600. * scale) as i32,
            Height: (610. * scale) as i32,
        })?;
    }
    apply_scale(&app, hwnd, scale)?;
    let ui = Ui {
        window,
        error_message: find(&root, "TransferErrorMessage")?,
        root,
        hwnd,
        scale: Cell::new(scale),
        folders: RefCell::default(),
        existing_zip: RefCell::default(),
        chosen_destination: RefCell::default(),
        pending_replace: RefCell::default(),
        message: RefCell::default(),
        timer: DispatcherQueue::GetForCurrentThread()?.CreateTimer()?,
        copy_timer: DispatcherQueue::GetForCurrentThread()?.CreateTimer()?,
        job: RefCell::default(),
    };
    ui.bind()?;
    ui.show_path()?;
    // Before the first layout WinUI can report selected text while the name
    // field still cannot receive keystrokes. Invalid launch arguments are
    // shown inside the window instead of closing GigaRelay at startup.
    let mut initial: Option<std::io::Result<Vec<PathBuf>>> = Some(
        std::env::args_os()
            .skip(1)
            .take(archive::MAX_FOLDERS + 1)
            .map(std::path::absolute)
            .collect(),
    );
    let mut loaded = false;
    ui.root.Loaded(&RoutedEventHandler::new(move |_, _| {
        if loaded {
            return Ok(());
        }
        loaded = true;
        action(|ui| {
            let root = ui.root.XamlRoot()?;
            root.Changed(
                &TypedEventHandler::<XamlRoot, XamlRootChangedEventArgs>::new(|_, _| {
                    action(|ui| {
                        let next = unsafe { GetDpiForWindow(ui.hwnd) } as f64 / 96.;
                        if next > 0.0 && (next - ui.scale.get()).abs() > f64::EPSILON {
                            ui.scale.set(next);
                            apply_scale(&ui.window.AppWindow()?, ui.hwnd, next)?;
                        }
                        Ok(())
                    });
                    Ok(())
                }),
            )?;
            Ok(())
        });
        if let Some(result) = initial.take() {
            match result {
                Ok(paths) if !paths.is_empty() => action(|ui| ui.add(paths)),
                Err(err) => action(|_| {
                    Err(anyhow::Error::from(err).context("Could not read the dropped path."))
                }),
                Ok(_) => {}
            }
        }
        Ok(())
    }))?;
    let window = ui.window.clone();
    ui.title_theme()?;
    UI.with(|slot| slot.set(ui).ok());
    window.Activate()?;
    let _ = shell::set_icon(hwnd, scale);
    Ok(())
}

fn action(f: impl FnOnce(&Ui) -> Result<()>) {
    UI.with(|slot| {
        if let Some(ui) = slot.get()
            && let Err(error) = f(ui)
            && ui.error(&format!("{error:#}")).is_err()
        {
            runtime::alert(&format!("{error:#}"));
        }
    });
}

fn find<T: Interface>(root: &FrameworkElement, name: &str) -> Result<T> {
    root.FindName(&HSTRING::from(name))
        .and_then(|o| o.cast())
        .with_context(|| format!("Missing WinUI control {name}"))
}

impl Ui {
    fn get<T: Interface>(&self, name: &str) -> Result<T> {
        find(&self.root, name)
    }

    fn text(&self, name: &str, value: &str) -> Result<()> {
        Ok(self
            .get::<TextBlock>(name)?
            .SetText(&HSTRING::from(value))?)
    }

    fn show(&self, name: &str, visible: bool) -> Result<()> {
        let v = if visible {
            Visibility::Visible
        } else {
            Visibility::Collapsed
        };
        Ok(self.get::<FrameworkElement>(name)?.SetVisibility(v)?)
    }

    fn error(&self, message: &str) -> Result<()> {
        self.error_message.SetText(&HSTRING::from(message))?;
        self.error_message.SetVisibility(if message.is_empty() {
            Visibility::Collapsed
        } else {
            Visibility::Visible
        })?;
        Ok(())
    }

    fn title_theme(&self) -> Result<()> {
        let dark = i32::from(self.root.ActualTheme()? == ElementTheme::Dark);
        // Older builds ignore this optional DWM attribute.
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark).cast(),
                size_of::<i32>() as u32,
            );
        }
        Ok(())
    }

    fn bind(&self) -> Result<()> {
        type Handler = fn(&Ui) -> Result<()>;
        let buttons: &[(&str, Handler)] = &[
            ("Browse", Self::browse),
            ("Add", Self::browse),
            ("Clear", Self::clear),
            ("ClearZip", Self::clear),
            ("Destination", Self::choose_destination),
            ("Start", Self::start),
            ("Cancel", Self::cancel),
            ("Copy", Self::copy_again),
            ("Again", Self::again),
        ];
        for &(name, handler) in buttons {
            self.get::<Button>(name)?
                .Click(&RoutedEventHandler::new(move |_, _| {
                    action(handler);
                    Ok(())
                }))?;
        }
        let name = self.get::<TextBox>("Name")?;
        name.TextChanged(&TextChangedEventHandler::new(|_, _| {
            // A queued change from clearing the hidden name field must
            // not overwrite the retry instructions for an existing ZIP.
            action(|ui| {
                if ui.existing_zip.borrow().is_none() {
                    ui.update_start()?;
                }
                Ok(())
            });
            Ok(())
        }))?;
        // Enter belongs to the name field only. Reuse the button's checks
        // and overwrite prompt, and ignore repeats when Enter is held down.
        name.KeyDown(&KeyEventHandler::new(|_, args| {
            let args = args.ok()?;
            if args.Key()? != VirtualKey::Enter {
                return Ok(());
            }
            args.SetHandled(true)?;
            if !args.KeyStatus()?.WasKeyDown {
                action(|ui| {
                    if ui.existing_zip.borrow().is_none()
                        && ui.get::<Button>("Start")?.IsEnabled()?
                    {
                        ui.start()?;
                    }
                    Ok(())
                });
            }
            Ok(())
        }))?;
        self.root
            .ActualThemeChanged(&TypedEventHandler::new(|_, _| {
                action(Self::title_theme);
                Ok(())
            }))?;
        self.timer.SetInterval(TimeSpan {
            Duration: 1_000_000,
        })?;
        self.timer.SetIsRepeating(true)?;
        self.timer.Tick(
            &TypedEventHandler::<DispatcherQueueTimer, IInspectable>::new(|_, _| {
                action(Self::tick);
                Ok(())
            }),
        )?;
        self.copy_timer.SetInterval(TimeSpan {
            Duration: 20_000_000,
        })?;
        self.copy_timer.SetIsRepeating(false)?;
        self.copy_timer.Tick(
            &TypedEventHandler::<DispatcherQueueTimer, IInspectable>::new(|_, _| {
                action(|ui| ui.text("CopyLabel", "Copy again"));
                Ok(())
            }),
        )?;
        self.window.AppWindow()?.Closing(&TypedEventHandler::<
            AppWindow,
            AppWindowClosingEventArgs,
        >::new(|_, args| {
            action(|ui| {
                // Closing the window also cancels any unanswered prompt.
                ui.pending_replace.take();
                let job = ui.job.borrow();
                if let Some(job) = job.as_ref() {
                    let cancelled = job.progress.cancelled.load(Ordering::Relaxed);
                    if cancelled && job.progress.saved() {
                        return Ok(());
                    }
                    args.ok()?.SetCancel(true)?;
                    ui.text(
                        "Hint",
                        if cancelled {
                            "Waiting for cancellation to finish…"
                        } else {
                            "Cancel the transfer before closing this window."
                        },
                    )?;
                }
                Ok(())
            });
            Ok(())
        }))?;
        self.bind_drop()
    }

    fn bind_drop(&self) -> Result<()> {
        let area = self.get::<FrameworkElement>("DropArea")?;
        area.DragOver(&DragEventHandler::new(|_, args| {
            let args = args.ok()?;
            if args
                .DataView()?
                .Contains(&StandardDataFormats::StorageItems()?)?
            {
                args.SetAcceptedOperation(DataPackageOperation::Copy)?;
                action(|ui| ui.show("Highlight", true));
            }
            args.SetHandled(true)
        }))?;
        area.DragLeave(&DragEventHandler::new(|_, _| {
            action(|ui| ui.show("Highlight", false));
            Ok(())
        }))?;
        area.Drop(&DragEventHandler::new(|_, args| {
            action(|ui| ui.show("Highlight", false));
            let args = args.ok()?;
            args.SetHandled(true)?;
            let data = args.DataView()?;
            if !data.Contains(&StandardDataFormats::StorageItems()?)? {
                return Ok(());
            }
            let dispatcher = DispatcherQueue::GetForCurrentThread()?;
            // Start the read here, then let WinUI finish the drag as soon as we return.
            // A manual deferral keeps Explorer and its thumbnail waiting for our callback.
            data.GetStorageItemsAsync()?.when(move |result| {
                let paths = result.and_then(|items| {
                    // One extra item signals an oversized drop without collecting it all.
                    (0..items.Size()?.min(archive::MAX_FOLDERS as u32 + 1))
                        .map(|i| Ok(PathBuf::from(items.GetAt(i)?.Path()?.to_os_string())))
                        .collect::<windows_core::Result<Vec<_>>>()
                });
                let _ = dispatcher.TryEnqueue(&DispatcherQueueHandler::new(move || {
                    action(|ui| ui.add(paths.clone()?));
                    Ok(())
                }));
            })
        }))?;
        Ok(())
    }

    fn browse(&self) -> Result<()> {
        let paths = shell::pick(self.hwnd, true)?;
        if !paths.is_empty() {
            self.add(paths)?;
        }
        Ok(())
    }

    fn choose_destination(&self) -> Result<()> {
        if let Some(path) = shell::pick(self.hwnd, false)?.pop() {
            self.chosen_destination.replace(Some(path));
            self.show_path()?;
            self.error("")?;
        }
        Ok(())
    }

    fn destination(&self) -> Option<PathBuf> {
        zip_destination(
            self.chosen_destination.borrow().as_deref(),
            &self.folders.borrow(),
        )
        .map(Path::to_owned)
    }

    fn show_path(&self) -> Result<()> {
        let path = self.destination().map_or_else(
            || "Beside the first folder".to_owned(),
            |p| p.display().to_string(),
        );
        self.text("Path", &path)?;
        ToolTipService::SetToolTip(
            &self.get::<Button>("Destination")?,
            &PropertyValue::CreateString(&HSTRING::from(path))?,
        )?;
        Ok(())
    }

    fn add(&self, paths: Vec<PathBuf>) -> Result<()> {
        if self.job.borrow().is_some()
            || self.pending_replace.borrow().is_some()
            || !self.message.borrow().is_empty()
        {
            return Ok(());
        }
        if let [path] = paths.as_slice()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            && path.is_file()
        {
            return self.select_zip(path.clone());
        }
        archive::validate_folders(&paths)?;
        ensure!(
            self.existing_zip.borrow().is_none(),
            "Clear the ZIP before adding folders."
        );
        // Check the combined selection before changing the visible list.
        let mut folders = self.folders.borrow().clone();
        for path in paths {
            if !folders
                .iter()
                .any(|existing| archive::same_folder_path(existing, &path))
            {
                folders.push(path);
            }
        }
        archive::validate_folders(&folders)?;
        let name = self.get::<TextBox>("Name")?;
        let suggest_name = self.folders.borrow().is_empty() && name.Text()?.is_empty();
        if suggest_name {
            name.SetText(&HSTRING::from(folders[0].file_name().unwrap()))?;
        }
        self.folders.replace(folders);
        self.render_folders()?;
        // Select only the initial suggestion. Adding more folders must
        // leave a name the user already typed alone.
        if suggest_name {
            self.window.Activate()?;
            name.Focus(FocusState::Programmatic)?;
            name.SelectAll()?;
        }
        Ok(())
    }

    fn select_zip(&self, path: PathBuf) -> Result<()> {
        self.text(
            "ZipFileName",
            &path
                .file_name()
                .context("Missing ZIP name")?
                .to_string_lossy(),
        )?;
        self.text("ZipLocation", &path.display().to_string())?;
        self.existing_zip.replace(Some(path));
        self.reset_folders()
    }

    fn clear(&self) -> Result<()> {
        self.existing_zip.take();
        self.reset_folders()
    }

    fn reset_folders(&self) -> Result<()> {
        self.folders.borrow_mut().clear();
        self.chosen_destination.take();
        self.get::<TextBox>("Name")?.SetText(h!(""))?;
        self.render_folders()
    }

    fn render_folders(&self) -> Result<()> {
        self.show_path()?;
        let rows = self.get::<StackPanel>("Folders")?.Children()?;
        rows.Clear()?;
        let folders = self.folders.borrow();
        let count = folders.len();
        let existing = self.existing_zip.borrow().is_some();
        self.show("Empty", count == 0 && !existing)?;
        self.show("ZipSelection", existing)?;
        self.show("NameField", !existing)?;
        self.show("SaveField", !existing)?;
        let label = if existing {
            "Upload ZIP"
        } else {
            "Zip and upload"
        };
        self.text("StartLabel", label)?;
        AutomationProperties::SetName(&self.get::<Button>("Start")?, &HSTRING::from(label))?;
        self.show("Selection", count > 0)?;
        self.text(
            "FolderCount",
            &format!("{count} folder{}", if count == 1 { "" } else { "s" }),
        )?;
        for folder in folders.iter() {
            let row = XamlReader::Load(&HSTRING::from(include_str!("FolderRow.xaml")))?
                .cast::<FrameworkElement>()?;
            find::<TextBlock>(&row, "Label")?
                .SetText(&HSTRING::from(folder.file_name().unwrap()))?;
            find::<TextBlock>(&row, "Location")?.SetText(&HSTRING::from(folder.as_os_str()))?;
            // Match by path instead of row position so rapid clicks cannot
            // remove past the end of the list.
            let target = folder.clone();
            find::<Button>(&row, "Remove")?.Click(&RoutedEventHandler::new(move |_, _| {
                let target = target.clone();
                action(|ui| {
                    if ui.job.borrow().is_some() || ui.pending_replace.borrow().is_some() {
                        return Ok(());
                    }
                    let (pos, removed) = {
                        let mut list = ui.folders.borrow_mut();
                        let Some(pos) = list
                            .iter()
                            .position(|p| archive::same_folder_path(p, &target))
                        else {
                            return Ok(());
                        };
                        (pos, list.remove(pos))
                    };
                    if ui.folders.borrow().is_empty() {
                        return ui.clear();
                    }
                    let name = ui.get::<TextBox>("Name")?;
                    if pos == 0 && name.Text()?.to_os_string() == removed.file_name().unwrap() {
                        let next = HSTRING::from(ui.folders.borrow()[0].file_name().unwrap());
                        name.SetText(&next)?;
                    }
                    ui.render_folders()
                });
                Ok(())
            }))?;
            rows.Append(&row)?;
        }
        self.error("")?;
        self.update_start()
    }

    fn update_start(&self) -> Result<()> {
        let name = self.get::<TextBox>("Name")?.Text()?.to_string();
        let reason = if self.existing_zip.borrow().is_some() {
            None
        } else if self.folders.borrow().is_empty() {
            Some("Choose folders or drop one ZIP to start.".to_owned())
        } else if name.trim().is_empty() {
            Some("Enter a ZIP name to start.".to_owned())
        } else {
            archive::zip_name(&name)
                .err()
                .map(|error| error.to_string())
        };
        self.get::<Button>("Start")?
            .SetIsEnabled(reason.is_none())?;
        self.show("StartHelp", reason.is_some())?;
        if let Some(reason) = reason {
            ToolTipService::SetToolTip(
                &self.get::<FrameworkElement>("StartHelp")?,
                &PropertyValue::CreateString(&HSTRING::from(&reason))?,
            )?;
            self.text("Hint", &reason)
        } else if self.existing_zip.borrow().is_none() {
            self.text(
                "Hint",
                "Press Enter in the ZIP name field to zip and upload.",
            )
        } else {
            self.text("Hint", "The link will be copied to your clipboard.")
        }
    }

    fn start(&self) -> Result<()> {
        if self.job.borrow().is_some() || self.pending_replace.borrow().is_some() {
            return Ok(());
        }
        if let Some(path) = self.existing_zip.borrow().clone() {
            return self.transfer(path, false);
        }
        let folders = self.folders.borrow().clone();
        archive::validate_folders(&folders)?;
        let name = archive::zip_name(&self.get::<TextBox>("Name")?.Text()?.to_string())?;
        let path = self
            .destination()
            .context("Choose a ZIP destination.")?
            .join(&name);
        if path.try_exists()? {
            ensure!(path.is_file(), "A folder already has that name.");
            return self.confirm_replace(path);
        }
        self.transfer(path, false)
    }

    fn confirm_replace(&self, path: PathBuf) -> Result<()> {
        let dialog = XamlReader::Load(&HSTRING::from(include_str!("ReplaceZipDialog.xaml")))?
            .cast::<ContentDialog>()?;
        dialog.SetXamlRoot(&self.root.XamlRoot()?)?;
        let content = dialog.cast::<FrameworkElement>()?;
        find::<TextBlock>(&content, "FileName")?.SetText(&HSTRING::from(
            path.file_name().context("Missing ZIP name")?,
        ))?;
        find::<TextBlock>(&content, "Folder")?.SetText(&HSTRING::from(
            path.parent().context("Missing ZIP folder")?.as_os_str(),
        ))?;

        // Keep WinUI responsive while the dialog is open. Only Replace can
        // start the transfer, and only for the path shown in this dialog.
        let dispatcher = DispatcherQueue::GetForCurrentThread()?;
        dialog.ShowAsync()?.when(move |result| {
            let _ = dispatcher.TryEnqueue(&DispatcherQueueHandler::new(move || {
                action(|ui| {
                    if let Some(path) = ui.pending_replace.take()
                        && result.clone()? == ContentDialogResult::Primary
                    {
                        ui.transfer(path, true)?;
                    }
                    Ok(())
                });
                Ok(())
            }));
        })?;
        self.pending_replace.replace(Some(path));
        Ok(())
    }

    fn transfer(&self, path: PathBuf, replace: bool) -> Result<()> {
        let existing = self.existing_zip.borrow().is_some();
        let folders = self.folders.borrow().clone();
        self.error("")?;
        self.text(
            "ArchiveName",
            &path
                .file_name()
                .context("Missing ZIP name")?
                .to_string_lossy(),
        )?;
        self.show("IncludedGroup", !existing)?;
        let included = folders
            .iter()
            .filter_map(|p| p.file_name())
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ");
        self.text("Included", &included)?;
        self.text("LocalZip", &path.display().to_string())?;
        self.text("Hint", "Keep this window open until the upload finishes.")?;
        self.get::<Button>("Cancel")?.SetIsEnabled(true)?;
        self.show("CancelHelp", false)?;
        self.screen("Transfer")?;
        let progress = Arc::new(Progress::default());
        if existing {
            progress.set(Phase::ReadingZip);
        }
        let target = path.clone();
        let state = progress.clone();
        let worker = thread::spawn(move || {
            if existing {
                return upload::existing_zip(&target, state, upload::send);
            }
            archive::create(&folders, &target, replace, &state).context("ZIP creation failed")?;
            let link = upload::send(&target, state).context("Upload failed")?;
            let text = archive::clipboard_text(&link, &folders);
            Ok((link, text))
        });
        self.job.replace(Some(Job {
            worker,
            progress,
            path,
        }));
        self.timer.Start()?;
        self.tick()
    }

    fn screen(&self, screen: &str) -> Result<()> {
        for (panel, controls) in [
            ("Editor", &["Editor", "StartGroup"][..]),
            ("Transfer", &["Transfer", "CancelGroup"][..]),
            ("Result", &["Result", "Again", "Copy"][..]),
        ] {
            for control in controls {
                self.show(control, screen == panel)?;
            }
        }
        Ok(())
    }

    fn cancel(&self) -> Result<()> {
        if let Some(job) = self.job.borrow().as_ref() {
            job.progress.cancelled.store(true, Ordering::Relaxed);
            self.get::<Button>("Cancel")?.SetIsEnabled(false)?;
            self.show("CancelHelp", true)?;
            self.text(
                "Hint",
                if job.progress.saved() {
                    "Stopping the upload. You can close this window."
                } else if self.existing_zip.borrow().is_some() {
                    "Stopping ZIP inspection…"
                } else {
                    "Stopping ZIP creation…"
                },
            )?;
        }
        Ok(())
    }

    fn tick(&self) -> Result<()> {
        {
            let state = self.job.borrow();
            let Some(job) = state.as_ref() else {
                return Ok(());
            };
            if !job.worker.is_finished() {
                let p = &job.progress;
                let (title, detail, percent) =
                    match *p.phase.lock().unwrap_or_else(|e| e.into_inner()) {
                        Phase::Scanning => ("Preparing ZIP", "Looking for files…".to_owned(), None),
                        Phase::ReadingZip => {
                            ("Reading ZIP", "Checking folder names…".to_owned(), None)
                        }
                        Phase::Compressing(n, total) => (
                            "Creating ZIP",
                            format!("{n} of {total} files compressed"),
                            Some(100. * n as f64 / total.max(1) as f64),
                        ),
                        Phase::Connecting => {
                            ("Connecting", "Finding a GigaFile server…".to_owned(), None)
                        }
                        Phase::Uploading(total) => {
                            let sent = p.bytes.load(Ordering::Relaxed);
                            let (detail, pct) = format_progress(sent, total);
                            ("Uploading", detail, Some(pct))
                        }
                        Phase::Verifying => (
                            "Verifying upload",
                            "Checking the remote ZIP size…".to_owned(),
                            None,
                        ),
                    };
                self.text(
                    "Title",
                    if p.cancelled.load(Ordering::Relaxed) {
                        "Cancelling…"
                    } else {
                        title
                    },
                )?;
                self.text("Details", &detail)?;
                let bar = self.get::<ProgressBar>("Progress")?;
                bar.SetIsIndeterminate(percent.is_none())?;
                if let Some(value) = percent {
                    bar.SetValue2(value)?;
                }
                return Ok(());
            }
        }
        self.timer.Stop()?;
        let job = self.job.take().unwrap();
        let result = job
            .worker
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("The worker stopped unexpectedly.")));
        let cancelled = job.progress.cancelled.load(Ordering::Relaxed);
        match result {
            Ok((link, text)) if !cancelled => {
                self.text("Title", "Upload complete")?;
                self.get::<TextBox>("Link")?.SetText(&HSTRING::from(link))?;
                self.get::<TextBox>("Message")?
                    .SetText(&HSTRING::from(&text))?;
                self.text("Saved", &format!("Local ZIP: {}", job.path.display()))?;
                self.message.replace(text);
                self.screen("Result")?;
                self.copy()
            }
            other => {
                self.screen("Editor")?;
                self.text("Title", "New upload")?;
                let saved = job.progress.saved();
                // A failed upload can reuse the finished archive with one click.
                if saved && self.existing_zip.borrow().is_none() {
                    self.select_zip(job.path)?;
                }
                self.text(
                    "Hint",
                    if saved {
                        "Your ZIP was kept. Click Upload ZIP to retry."
                    } else if self.existing_zip.borrow().is_some() {
                        "The original ZIP was left unchanged."
                    } else {
                        "No new ZIP was saved."
                    },
                )?;
                if cancelled {
                    self.error("Transfer cancelled.")
                } else if let Err(e) = other {
                    self.error(&format!("{e:#}"))
                } else {
                    Ok(())
                }
            }
        }
    }

    fn copy(&self) -> Result<()> {
        self.text("Hint", "Select the clipboard text or try Copy again.")?;
        shell::copy(&self.message.borrow()).context("Could not copy the result")?;
        self.error("")?;
        self.text(
            "Hint",
            if self.message.borrow().contains('\n') {
                "Link and folder names copied to your clipboard."
            } else {
                "Link copied to your clipboard."
            },
        )
    }

    fn copy_again(&self) -> Result<()> {
        // Only acknowledge a successful manual copy. Restart on repeated clicks.
        self.reset_copy_label()?;
        self.copy()?;
        self.text("CopyLabel", "Copied")?;
        Ok(self.copy_timer.Start()?)
    }

    fn reset_copy_label(&self) -> Result<()> {
        self.copy_timer.Stop()?;
        self.text("CopyLabel", "Copy again")
    }

    fn again(&self) -> Result<()> {
        self.reset_copy_label()?;
        self.message.borrow_mut().clear();
        self.text("Title", "New upload")?;
        self.screen("Editor")?;
        self.clear()
    }
}
