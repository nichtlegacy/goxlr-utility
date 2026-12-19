use anyhow::{Result, bail};
use cpal::Device;
use cpal::traits::{DeviceTrait, HostTrait};

pub struct CpalConfiguration {}

impl CpalConfiguration {
    #[cfg(target_os = "windows")]
    pub(crate) fn get_device(device: Option<String>, input: bool) -> Result<Device> {
        // Under Windows, we just want a device, we don't care about its formats, it's either
        // and input device, or an output device, And we can match that by the bool.
        let mut cpal_device = None;

        // The Goal here is to find a device by host, and name, Nothing else.
        if let Some(device_name) = device
            && let Some(position) = device_name.find('*')
        {
            let str_host = &device_name[0..position];
            let str_device = &device_name[position + 1..device_name.len()];

            // Grab the Correct host...
            let cpal_host_list = cpal::available_hosts();
            let host_id = cpal_host_list.iter().find(|x| x.name() == str_host);

            if let Some(host_id) = host_id
                && let Ok(host) = cpal::host_from_id(*host_id)
            {
                // Check the relevant input and output group for the device
                cpal_device = if input {
                    if let Ok(mut devices) = host.input_devices() {
                        devices.find(|x| {
                            x.name().unwrap_or_else(|_| "UNKNOWN".to_string()) == str_device
                        })
                    } else {
                        None
                    }
                } else if let Ok(mut devices) = host.output_devices() {
                    devices
                        .find(|x| x.name().unwrap_or_else(|_| "UNKNOWN".to_string()) == str_device)
                } else {
                    None
                }
            };
        }

        if let Some(device) = cpal_device {
            Ok(device)
        } else {
            let host = cpal::default_host();
            let default_device = if input {
                host.default_input_device()
            } else {
                host.default_output_device()
            };

            match default_device {
                Some(device) => Ok(device),
                None => bail!("Unable to find Default Device"),
            }
        }
    }

    // We'll CFG NOT WINDOWS here, this file isn't included on Linux, so this implies MacOS
    #[cfg(not(target_os = "windows"))]
    pub(crate) fn get_device(device: Option<String>, input: bool) -> Result<Device> {
        // A hidden or disconnected sampler must never fall back to the default mic or speakers.
        if let Some(device_name) = device {
            if let Some((host_name, name)) = device_name.split_once('*')
                && let Some(id) = cpal::available_hosts()
                    .into_iter()
                    .find(|id| id.name() == host_name)
                && let Ok(host) = cpal::host_from_id(id)
                && let Ok(mut devices) = host.devices()
                && let Some(device) = devices.find(|device| {
                    device.name().is_ok_and(|candidate| candidate == name)
                        && if input {
                            Self::device_is_input(device)
                        } else {
                            Self::device_is_output(device)
                        }
                })
            {
                return Ok(device);
            }
            bail!("Audio device unavailable: {device_name}");
        } else {
            let host = cpal::default_host();
            let default_device = if input {
                host.default_input_device()
            } else {
                host.default_output_device()
            };

            match default_device {
                Some(device) => Ok(device),
                None => bail!("Unable to find Default Device"),
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn get_outputs() -> Vec<String> {
        super::macos_devices::device_names(false)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn get_inputs() -> Vec<String> {
        super::macos_devices::device_names(true)
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn get_outputs() -> Vec<String> {
        let mut list: Vec<String> = vec![];

        let available_hosts = cpal::available_hosts();
        for host_id in available_hosts {
            let host = cpal::host_from_id(host_id).unwrap();
            let devices = host.output_devices().unwrap();
            for device in devices {
                list.push(format!("{}*{}", host_id.name(), device.name().unwrap()));
            }
        }
        list
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn get_inputs() -> Vec<String> {
        let mut list: Vec<String> = vec![];

        let available_hosts = cpal::available_hosts();
        for host_id in available_hosts {
            let host = cpal::host_from_id(host_id).unwrap();
            let devices = host.input_devices().unwrap();
            for device in devices {
                list.push(format!("{}*{}", host_id.name(), device.name().unwrap()));
            }
        }
        list
    }

    // These two functions are only used on MacOS, so we'll limit them
    #[cfg(not(target_os = "windows"))]
    fn device_is_input(device: &Device) -> bool {
        device
            .supported_input_configs()
            .map(|mut iter| iter.next().is_some())
            .unwrap_or(false)
    }

    #[cfg(not(target_os = "windows"))]
    fn device_is_output(device: &Device) -> bool {
        device
            .supported_output_configs()
            .map(|mut iter| iter.next().is_some())
            .unwrap_or(false)
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn missing_sampler_does_not_open_the_default_device() {
    for input in [true, false] {
        let missing = "CoreAudio*GoXLR missing sampler test".to_string();
        assert!(CpalConfiguration::get_device(Some(missing), input).is_err());
    }
}
