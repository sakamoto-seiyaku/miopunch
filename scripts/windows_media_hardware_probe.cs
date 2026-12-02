// Narrow, headless AMD AMF encode / D3D11 decoder-creation diagnostic.
// AMF ABI: GPUOpen-LibrariesAndSDKs/AMF public C headers (MIT).
// D3D11 ABI: Microsoft d3d11.h. Direct decoder creation is checked separately
// from actual frame decoding through AMF hardware decoders on the same device.
//
// AMF interface declaration license:
// Copyright (c) 2016 Advanced Micro Devices, Inc. All rights reserved.
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;

public static class MioCubeHardwareProbe
{
    [DllImport("dxgi.dll")] static extern int CreateDXGIFactory1(ref Guid iid, out IntPtr factory);
    [DllImport("d3d11.dll")] static extern int D3D11CreateDevice(IntPtr adapter, int type, IntPtr software, uint flags, IntPtr levels, uint count, uint sdk, out IntPtr device, out uint level, out IntPtr context);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] static extern IntPtr LoadLibraryW(string path);
    [DllImport("kernel32.dll")] static extern IntPtr GetProcAddress(IntPtr library, string name);
    [DllImport("kernel32.dll")] static extern bool FreeLibrary(IntPtr library);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int NoArg(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int OutPtr(IntPtr self, out IntPtr value);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Query(IntPtr self, ref Guid iid, out IntPtr value);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int EnumAdapter(IntPtr self, uint index, out IntPtr adapter);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int GetDesc(IntPtr self, out AdapterDesc desc);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int GetConfigCount(IntPtr self, ref DecoderDesc desc, out uint count);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int GetConfig(IntPtr self, ref DecoderDesc desc, uint index, IntPtr config);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateDecoder(IntPtr self, ref DecoderDesc desc, IntPtr config, out IntPtr decoder);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int SetCache(IntPtr self, [MarshalAs(UnmanagedType.LPWStr)] string path);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate int Version(out ulong version);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate int Init(ulong version, out IntPtr factory);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int InitDX11(IntPtr self, IntPtr device, int version);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int CreateComponent(IntPtr self, IntPtr context, [MarshalAs(UnmanagedType.LPWStr)] string name, out IntPtr component);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Property(IntPtr self, [MarshalAs(UnmanagedType.LPWStr)] string name, Variant value);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int ComponentInit(IntPtr self, int format, int width, int height);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int AllocSurface(IntPtr self, int memory, int format, int width, int height, out IntPtr surface);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int AllocBuffer(IntPtr self, int memory, UIntPtr size, out IntPtr buffer);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void GetDevice(IntPtr self, out IntPtr device);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate long GetTime(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate IntPtr PlaneAt(IntPtr self, UIntPtr index);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate IntPtr Native(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate UIntPtr Size(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int ConvertMemory(IntPtr self, int memory);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate int Submit(IntPtr self, IntPtr data);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate void SetTime(IntPtr self, long timestamp);

    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] struct AdapterDesc
    {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=128)] public string Description;
        public uint VendorId, DeviceId, SubSysId, Revision;
        public UIntPtr DedicatedVideoMemory, DedicatedSystemMemory, SharedSystemMemory;
        public uint LuidLow; public int LuidHigh; public uint Flags;
    }
    [StructLayout(LayoutKind.Sequential)] struct DecoderDesc { public Guid Profile; public uint Width, Height, Format; }
    [StructLayout(LayoutKind.Explicit, Size=24)] struct Variant
    {
        [FieldOffset(0)] public int Type;
        [FieldOffset(8)] public long Value;
        [FieldOffset(8)] public uint First;
        [FieldOffset(12)] public uint Second;
    }
    static T Method<T>(IntPtr obj, int slot) where T: class
    {
        return (T)(object)Marshal.GetDelegateForFunctionPointer(Marshal.ReadIntPtr(Marshal.ReadIntPtr(obj), slot*IntPtr.Size), typeof(T));
    }
    static void Check(int result, string operation)
    {
        if(result != 0) throw new InvalidOperationException(operation+" returned "+result+" (0x"+result.ToString("X8")+")");
    }
    static Dictionary<string,object> Record(params object[] entries)
    {
        var result=new Dictionary<string,object>();
        for(int i=0;i<entries.Length;i+=2) result[(string)entries[i]]=entries[i+1];
        return result;
    }
    static void Release(ref IntPtr obj, bool amf)
    {
        if(obj != IntPtr.Zero) { Method<NoArg>(obj, amf?1:2)(obj); obj=IntPtr.Zero; }
    }
    static Variant Integer(long value) { return new Variant { Type=2, Value=value }; }
    static Variant Pair(int type, uint first, uint second) { return new Variant { Type=type, First=first, Second=second }; }

    static Dictionary<string,object> Decoder(IntPtr device, string codec, string profile)
    {
        IntPtr video=IntPtr.Zero, decoder=IntPtr.Zero, config=Marshal.AllocHGlobal(100);
        var result=Record("codec",codec,"test","D3D11 CreateVideoDecoder only","framesDecoded",0);
        try
        {
            var iid=new Guid("10ec4d5b-975a-4689-b9e4-d0aac30fe333");
            Check(Method<Query>(device,0)(device, ref iid, out video),"ID3D11VideoDevice");
            var desc=new DecoderDesc { Profile=new Guid(profile), Width=1920, Height=1080, Format=103 };
            uint count; Check(Method<GetConfigCount>(video,14)(video,ref desc,out count),"GetVideoDecoderConfigCount");
            result["configCount"]=count; result["profile"]=profile; result["format"]="NV12";
            var attempts=new List<object>();
            for(uint i=0;i<count;i++)
            {
                Check(Method<GetConfig>(video,15)(video,ref desc,i,config),"GetVideoDecoderConfig");
                int hr=Method<CreateDecoder>(video,3)(video,ref desc,config,out decoder);
                attempts.Add(Record("index",i,"hresult",hr,"bitstreamRaw",Marshal.ReadInt32(config,48)));
                if(hr==0) { result["decoderCreated"]=true; break; }
            }
            result["attempts"]=attempts;
            if(decoder==IntPtr.Zero) result["decoderCreated"]=false;
        }
        catch(Exception e) { result["error"]=e.Message; result["decoderCreated"]=false; }
        finally { Release(ref decoder,false); Release(ref video,false); Marshal.FreeHGlobal(config); }
        return result;
    }

    static Dictionary<string,object> DecodeFrames(IntPtr factory, IntPtr context, IntPtr device, string codec,
        List<byte[]> packets, int frameWidth, int frameHeight, int paddingBottom, long frameTicks)
    {
        string id=codec=="h264"?"AMFVideoDecoderUVD_H264_AVC":codec=="hevc"?"AMFVideoDecoderHW_H265_HEVC":"AMFVideoDecoderHW_AV1";
        var result=Record("component",id,"framesDecoded",0,"hardwareDecodedFrames",false,
            "contentHeight",frameHeight,"paddingBottomRows",paddingBottom);
        IntPtr decoder=IntPtr.Zero;
        try
        {
            Console.WriteLine("stage: AMF DX11 decode "+codec);
            Check(Method<CreateComponent>(factory,1)(factory,context,id,out decoder),"Create hardware decoder");
            Check(Method<ComponentInit>(decoder,17)(decoder,1,frameWidth,frameHeight+paddingBottom),"Decoder Init NV12");
            for(int index=0;index<packets.Count;index++)
            {
                IntPtr buffer=IntPtr.Zero;
                try
                {
                    byte[] packet=packets[index];
                    Check(Method<AllocBuffer>(context,43)(context,1,new UIntPtr((uint)packet.Length),out buffer),"Alloc compressed buffer");
                    Marshal.Copy(packet,0,Method<Native>(buffer,25)(buffer),packet.Length);
                    Method<SetTime>(buffer,19)(buffer,index*frameTicks);
                    Check(Method<Submit>(decoder,22)(decoder,buffer),"Decoder SubmitInput");
                }
                finally { Release(ref buffer,true); }
            }
            Check(Method<NoArg>(decoder,20)(decoder),"Decoder Drain");
            var frames=new List<object>(); var clock=System.Diagnostics.Stopwatch.StartNew();
            while(clock.Elapsed.TotalSeconds<15)
            {
                IntPtr data=IntPtr.Zero, surface=IntPtr.Zero, texture=IntPtr.Zero, textureDevice=IntPtr.Zero;
                try
                {
                    int status=Method<OutPtr>(decoder,23)(decoder,out data);
                    if(data!=IntPtr.Zero)
                    {
                        var iid=new Guid("3075dbe3-8718-4cfa-86fb-2114c0a5a451");
                        Check(Method<Query>(data,2)(data,ref iid,out surface),"Query decoded surface");
                        int memory=Method<NoArg>(surface,13)(surface);
                        if(memory!=3) throw new InvalidOperationException("decoder output was not DX11 memory: "+memory);
                        IntPtr plane=Method<PlaneAt>(surface,25)(surface,UIntPtr.Zero);
                        IntPtr native=Method<Native>(plane,4)(plane);
                        iid=new Guid("6f15aaf2-d208-4e89-9ab4-489535d34f9c");
                        Check(Method<Query>(native,0)(native,ref iid,out texture),"Query ID3D11Texture2D");
                        Method<GetDevice>(texture,3)(texture,out textureDevice);
                        if(textureDevice!=device) throw new InvalidOperationException("decoded texture belongs to another device");
                        long pts=Method<GetTime>(surface,20)(surface);
                        int sourceFrame=checked((int)(pts/frameTicks));
                        Check(Method<ConvertMemory>(surface,15)(surface,1),"Read back decoded self-test frame");
                        plane=Method<PlaneAt>(surface,25)(surface,UIntPtr.Zero);
                        int pitch=Method<NoArg>(plane,10)(plane), width=Method<NoArg>(plane,8)(plane), height=Method<NoArg>(plane,9)(plane);
                        if(width!=frameWidth || height!=frameHeight+paddingBottom || pitch<width || sourceFrame<0 || sourceFrame>=4)
                            throw new InvalidOperationException("decoded self-test geometry or timestamp did not match: "+width+"x"+height+", source frame "+sourceFrame);
                        byte[] luma=new byte[pitch*height]; Marshal.Copy(Method<Native>(plane,4)(plane),luma,0,luma.Length);
                        double difference=0, mean=0;
                        for(int y=0;y<frameHeight;y++) for(int x=0;x<width;x++)
                        {
                            int actual=luma[y*pitch+x], expected=16+(x+y+sourceFrame*11)%220;
                            difference+=Math.Abs(actual-expected); mean+=actual;
                        }
                        difference/=(double)width*frameHeight; mean/=(double)width*frameHeight;
                        var witness=Record("pts",pts,"sourceFrame",sourceFrame,"memoryBeforeReadback","AMF_MEMORY_DX11","nativeTextureSameDevice",true,"width",width,"height",height,"lumaMean",mean,"lumaMeanAbsoluteError",difference);
                        if(paddingBottom!=0)
                        {
                            double paddedLuma=0;
                            for(int y=frameHeight;y<height;y++) for(int x=0;x<width;x++) paddedLuma+=luma[y*pitch+x];
                            witness["paddingLumaMean"]=paddedLuma/(width*paddingBottom);
                        }
                        frames.Add(witness);
                        if(difference>20) throw new InvalidOperationException("decoded self-test pixels failed");
                    }
                    if(status==23) break;
                    if(status!=0 && status!=24 && status!=26 && status!=27) Check(status,"Decoder QueryOutput");
                    if(data==IntPtr.Zero) Thread.Sleep(10);
                }
                finally { Release(ref textureDevice,false); Release(ref texture,false); Release(ref surface,true); Release(ref data,true); }
            }
            result["frames"]=frames; result["framesDecoded"]=frames.Count;
            result["hardwareDecodedFrames"]=frames.Count==packets.Count && frames.Count==4;
        }
        catch(Exception e) { result["error"]=e.Message; }
        finally
        {
            if(decoder!=IntPtr.Zero) Method<NoArg>(decoder,19)(decoder);
            Release(ref decoder,true);
        }
        return result;
    }

    static Dictionary<string,object> Encode(IntPtr factory, IntPtr context, IntPtr device, string codec, string componentId,
        string prefix, string directory, int width, int height, int fps, int bitrate)
    {
        IntPtr component=IntPtr.Zero;
        var result=Record("codec",codec,"component",componentId,"source","self-generated NV12","width",width,"height",height,
            "targetFps",fps,"targetBitsPerSecond",bitrate,"framesSubmitted",0,"packets",0,"bytes",0);
        long frameTicks=10000000L/fps; // AMF media timestamps are 100 ns units.
        int paddingBottom=codec=="av1" && width==1920 && height==1080 ? 2 : 0;
        try
        {
            Console.WriteLine("stage: AMF create "+codec);
            Check(Method<CreateComponent>(factory,1)(factory,context,componentId,out component),"CreateComponent");
            Check(Method<Property>(component,3)(component,prefix+"Usage",Integer(0)),"Usage");
            Check(Method<Property>(component,3)(component,prefix+"FrameSize",Pair(5,(uint)width,(uint)height)),"FrameSize");
            Check(Method<Property>(component,3)(component,prefix+"FrameRate",Pair(7,(uint)fps,1)),"FrameRate");
            Check(Method<Property>(component,3)(component,prefix+"TargetBitrate",Integer(bitrate)),"TargetBitrate");
            if(paddingBottom!=0)
            {
                // AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE_64X16_1080P_CODED_1082.
                Check(Method<Property>(component,3)(component,"Av1AlignmentMode",Integer(2)),"AV1 1080p alignment");
                result["av1AlignmentMode"]="64X16_1080P_CODED_1082";
            }
            // MSVC AMFComponent C vtable: Init 17, Terminate 19, Drain 20, SubmitInput 22, QueryOutput 23.
            Check(Method<ComponentInit>(component,17)(component,1,width,height),"Init NV12");
            result["initialized"]=true;
            var path=Path.Combine(directory,codec+".bin");
            int packets=0, bytes=0; var compressed=new List<byte[]>(); var lengths=new List<int>();
            using(var output=File.Create(path))
            {
                for(int frame=0;frame<4;frame++)
                {
                    IntPtr surface=IntPtr.Zero;
                    try
                    {
                        Check(Method<AllocSurface>(context,44)(context,1,1,width,height,out surface),"AllocSurface host NV12");
                        for(uint plane=0;plane<2;plane++)
                        {
                            IntPtr p=Method<PlaneAt>(surface,25)(surface,new UIntPtr(plane));
                            int pitch=Method<NoArg>(p,10)(p), planeHeight=Method<NoArg>(p,9)(p);
                            byte[] data=new byte[pitch*planeHeight];
                            for(int y=0;y<planeHeight;y++) for(int x=0;x<pitch;x++) data[y*pitch+x]=(byte)(plane==0?16+(x+y+frame*11)%220:128);
                            Marshal.Copy(data,0,Method<Native>(p,4)(p),data.Length);
                        }
                        Check(Method<ConvertMemory>(surface,15)(surface,3),"Convert surface to DX11");
                        int memory=Method<NoArg>(surface,13)(surface);
                        if(memory!=3) throw new InvalidOperationException("surface was not DX11 memory");
                        result["inputMemory"]="AMF_MEMORY_DX11";
                        Method<SetTime>(surface,19)(surface,frame*frameTicks);
                        Check(Method<Submit>(component,22)(component,surface),"SubmitInput");
                        result["framesSubmitted"]=frame+1;
                    }
                    finally { Release(ref surface,true); }
                }
                Check(Method<NoArg>(component,20)(component),"Drain");
                var clock=System.Diagnostics.Stopwatch.StartNew();
                while(clock.Elapsed.TotalSeconds<15)
                {
                    IntPtr data=IntPtr.Zero, buffer=IntPtr.Zero;
                    try
                    {
                        int status=Method<OutPtr>(component,23)(component,out data);
                        if(data!=IntPtr.Zero)
                        {
                            var iid=new Guid("b04b7248-b6f0-4321-b691-baa4740f9fcb");
                            Check(Method<Query>(data,2)(data,ref iid,out buffer),"Query AMFBuffer");
                            int length=checked((int)Method<Size>(buffer,24)(buffer).ToUInt64());
                            byte[] packet=new byte[length]; Marshal.Copy(Method<Native>(buffer,25)(buffer),packet,0,length);
                            output.Write(packet,0,length); packets++; bytes+=length;
                            compressed.Add(packet); lengths.Add(length);
                        }
                        if(status==23) break; // AMF_EOF
                        if(status!=0 && status!=24) Check(status,"QueryOutput");
                        if(data==IntPtr.Zero) Thread.Sleep(10);
                    }
                    finally { Release(ref buffer,true); Release(ref data,true); }
                }
            }
            result["packets"]=packets; result["bytes"]=bytes; result["sample"]=Path.GetFileName(path);
            result["packetLengths"]=lengths;
            result["hardwareEncodeProducedPackets"]=packets==4 && bytes>0;
            result["decodeSelfTest"]=DecodeFrames(factory,context,device,codec,compressed,width,height,paddingBottom,frameTicks);
        }
        catch(Exception e) { result["error"]=e.Message; result["hardwareEncodeProducedPackets"]=false; }
        finally
        {
            if(component!=IntPtr.Zero) Method<NoArg>(component,19)(component);
            Release(ref component,true);
        }
        return result;
    }

    public static object Run(string directory, bool hd)
    {
        if(IntPtr.Size!=8) throw new InvalidOperationException("64-bit process required");
        var result=Record("host",Environment.MachineName,"test","headless hardware capability diagnosis","desktopCaptured",false,"inputInjected",false);
        IntPtr dxgi=IntPtr.Zero, adapter=IntPtr.Zero, device=IntPtr.Zero, immediate=IntPtr.Zero, library=IntPtr.Zero, context=IntPtr.Zero;
        try
        {
            var iid=new Guid("770aae78-f26f-4dba-a829-253c83d1b387");
            Check(CreateDXGIFactory1(ref iid,out dxgi),"CreateDXGIFactory1");
            var adapters=new List<object>();
            for(uint index=0;;index++)
            {
                IntPtr candidate; int hr=Method<EnumAdapter>(dxgi,12)(dxgi,index,out candidate);
                if(hr==unchecked((int)0x887A0002)) break;
                Check(hr,"EnumAdapters1");
                AdapterDesc desc; Check(Method<GetDesc>(candidate,10)(candidate,out desc),"GetDesc1");
                adapters.Add(Record("index",index,"description",desc.Description,"vendorId",desc.VendorId,"deviceId",desc.DeviceId,"flags",desc.Flags,"luidLow",desc.LuidLow,"luidHigh",desc.LuidHigh));
                if(desc.VendorId==0x1002 && (desc.Flags&2)==0 && adapter==IntPtr.Zero) { adapter=candidate; result["selectedAdapter"]=desc.Description; }
                else Release(ref candidate,false);
            }
            result["adapters"]=adapters;
            if(adapter==IntPtr.Zero) throw new InvalidOperationException("no physical AMD DXGI adapter; no WARP fallback");
            uint level; Check(D3D11CreateDevice(adapter,0,IntPtr.Zero,0x800,IntPtr.Zero,0,7,out device,out level,out immediate),"D3D11CreateDevice VIDEO_SUPPORT");
            result["d3dFeatureLevel"]=level;
            result["decode"]=new object[] {
                Decoder(device,"h264","1b81be68-a0c7-11d3-b984-00c04f2e73c5"),
                Decoder(device,"hevc","5b11d51b-2f4c-4452-bcc3-09f2a1160cc0"),
                Decoder(device,"av1","b8be4ccb-cf53-46ba-8d59-d6b8a6da5d2a") };
            library=LoadLibraryW(Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.System),"amfrt64.dll"));
            if(library==IntPtr.Zero) throw new InvalidOperationException("LoadLibrary AMF failed: "+Marshal.GetLastWin32Error());
            ulong version; Check(((Version)Marshal.GetDelegateForFunctionPointer(GetProcAddress(library,"AMFQueryVersion"),typeof(Version)))(out version),"AMFQueryVersion");
            result["amfVersion"]=String.Format("{0}.{1}.{2}.{3}",version>>48,(version>>32)&65535,(version>>16)&65535,version&65535);
            IntPtr factory; Check(((Init)Marshal.GetDelegateForFunctionPointer(GetProcAddress(library,"AMFInit"),typeof(Init)))(version,out factory),"AMFInit");
            Check(Method<SetCache>(factory,2)(factory,directory),"AMF SetCacheFolder");
            Check(Method<OutPtr>(factory,0)(factory,out context),"AMF CreateContext");
            Check(Method<InitDX11>(context,18)(context,device,110),"AMF InitDX11");
            int width=hd?1920:256, height=hd?1080:256, fps=hd?60:30;
            int h264Bitrate=hd?2777000:1000000, otherBitrate=hd?2083000:1000000;
            result["encode"]=new object[] {
                Encode(factory,context,device,"av1","AMFVideoEncoderHW_AV1","Av1",directory,width,height,fps,otherBitrate),
                Encode(factory,context,device,"hevc","AMFVideoEncoderHW_HEVC","Hevc",directory,width,height,fps,otherBitrate),
                Encode(factory,context,device,"h264","AMFVideoEncoderVCE_AVC","",directory,width,height,fps,h264Bitrate) };
        }
        catch(Exception e) { result["error"]=e.Message; }
        finally
        {
            if(context!=IntPtr.Zero) Method<NoArg>(context,13)(context);
            Release(ref context,true);
            Release(ref immediate,false); Release(ref device,false); Release(ref adapter,false); Release(ref dxgi,false);
            if(library!=IntPtr.Zero) FreeLibrary(library);
        }
        return result;
    }
}
