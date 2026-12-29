use std::cell::OnceCell;

use anyhow::Context;
#[cfg(not(feature = "portable"))]
use naui_winui3::bootstrap::{PackageDependency, Version};
use naui_winui3::{
    ApartmentType, ChildClass, Compose, CreateInstanceFn,
    Microsoft::UI::Xaml::{
        Application, ApplicationInitializationCallback,
        Controls::XamlControlsResources,
        IApplicationFactory, IApplicationFactory_Vtbl, IApplicationOverrides,
        IApplicationOverrides_Impl, LaunchActivatedEventArgs,
        Markup::{IXamlMetadataProvider, IXamlMetadataProvider_Impl, IXamlType, XmlnsDefinition},
        XamlTypeInfo::XamlControlsXamlMetaDataProvider,
    },
    Windows::UI::Xaml::Interop::TypeName,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
use windows_core::{
    Array, HSTRING, IInspectable_Vtbl, Ref, Result, imp::WeakRefCount, implement, w,
};

thread_local! {
    static APP: OnceCell<Application> = const { OnceCell::new() };
}

pub fn alert(message: &str) {
    // The UTF-16 buffers stay valid throughout this synchronous call.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            w!("GigaRelay"),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub fn run() -> anyhow::Result<()> {
    // Portable releases use only the runtime shipped alongside the EXE.
    #[cfg(feature = "portable")]
    {
        use windows::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        // Load before WinRT activation and keep it loaded for the process lifetime.
        unsafe {
            LoadLibraryExW(
                w!("Microsoft.WindowsAppRuntime.dll"),
                None,
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .context("Extract the whole GigaRelay ZIP before starting the app.")?;
    }
    #[cfg(not(feature = "portable"))]
    let _runtime = Version::ALL
        .iter()
        .find_map(|v| PackageDependency::initialize(*v).ok())
        .context("Install the Windows App Runtime for your architecture, then reopen GigaRelay.")?;
    naui_winui3::init_apartment(ApartmentType::SingleThreaded)?;

    Application::Start(&ApplicationInitializationCallback::new(|_| {
        XamlControlsXamlMetaDataProvider::Initialize()?;
        let app = Compose::compose(App {
            metadata: XamlControlsXamlMetaDataProvider::new()?,
        })?;
        APP.with(|slot| slot.set(app).ok());
        Ok(())
    }))?;
    Ok(())
}

// WinUI calls the composed Application for launch and type resolution when
// loading the embedded XAML. There are no application-specific XAML types.
#[implement(IApplicationOverrides, IXamlMetadataProvider)]
struct App {
    metadata: XamlControlsXamlMetaDataProvider,
}

impl IApplicationOverrides_Impl for App_Impl {
    fn OnLaunched(&self, _: Ref<'_, LaunchActivatedEventArgs>) -> Result<()> {
        Application::Current()?
            .Resources()?
            .MergedDictionaries()?
            .Append(&XamlControlsResources::new()?)?;
        if let Err(error) = crate::ui::launch() {
            alert(&format!("Could not open GigaRelay.\n\n{error:#}"));
            Application::Current()?.Exit()?;
        }
        Ok(())
    }
}

impl IXamlMetadataProvider_Impl for App_Impl {
    fn GetXamlType(&self, ty: &TypeName) -> Result<IXamlType> {
        self.metadata.GetXamlType(ty)
    }

    fn GetXamlTypeByFullName(&self, name: &HSTRING) -> Result<IXamlType> {
        self.metadata.GetXamlTypeByFullName(name)
    }

    fn GetXmlnsDefinitions(&self) -> Result<Array<XmlnsDefinition>> {
        self.metadata.GetXmlnsDefinitions()
    }
}

impl ChildClass for App {
    type BaseType = Application;
    type FactoryInterface = IApplicationFactory;

    fn create_interface_fn(vtable: &IApplicationFactory_Vtbl) -> CreateInstanceFn {
        vtable.CreateInstance
    }
    fn identity_vtable(outer: &mut App_Impl) -> &mut &'static IInspectable_Vtbl {
        &mut outer.identity
    }
    fn ref_count(outer: &App_Impl) -> &WeakRefCount {
        &outer.count
    }
    fn into_outer(self) -> App_Impl {
        self.into_outer()
    }
}
